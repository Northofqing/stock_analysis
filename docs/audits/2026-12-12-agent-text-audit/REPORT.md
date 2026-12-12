# 仓内 agent 文本审计（2026-12-12）

范围：仓库里所有会被智能体读到的非结构化文本——根指令、技能、`docs/` 规范与设计、
Cursor/Claude 的 hook 注入、以及 `.planning`/`.superpowers` 里的计划态。
方法：先按"能否被机制替代"分类，能替代的迁进代码/测试/lint 后删字；剩下的用预注册消融实验
（`PRE-REGISTRATION.md`）决定去留。

可复现命令：

```bash
python3 scripts/agent-docs/inventory.py        # 字节与分桶
python3 scripts/agent-docs/check.py            # 文本契约（CI 门禁）
bash tools/compliance/lib/check_no_nohup_monitor.sh
python3 -m unittest scripts.tests.test_agent_docs scripts.tests.test_verify_scope
```

## 0. 结论

- 常驻上下文（`AGENTS.md`+`CLAUDE.md`）从 **7,922 B 降到 3,568 B（-55%）**。删掉的是数字、命令清单、
  部署仪式、死配置、"已恢复"状态，以及实验证明可被代码/脚本替代的就绪判据；留下的是自动化检查
  抓不到的事实与判断。
- 新增 4 个机制替代文字：文本契约检查、改动范围→验证命令的脚本、nohup 服务启动 lint、
  durable 策略目录的结构不变式测试；配 15 个自测用例（7 + 8）。
- 机制化过程中查出 5 处文字已经与代码/现状不一致，其中两处最贵：`scripts/deploy_monitor_manual.sh`
  用 `nohup` 直启 monitor，而 `CLAUDE.md` 明令禁止；`CLAUDE.md` 说生产由 launchd 管理，实际
  LaunchAgent 已在 2026-12-09 停用、生产跑的是脚本拉起的独立进程。
- 47 个仓内技能里，21 个 Claude 会话（178 MB transcript）只调用过 1 个（`code-review`，2 次）。
- 扫描时的 393 份按需文档中，268 份（68%，2.95 MB）从未在任何 transcript 里被提到；包括 `CLAUDE.md`
  自己指向的 `docs/audits/2026-09-21-系统评估.md`。
- 消融的两个假设都被证伪：T1 就绪判定与 T2 验证规则在 A/B 两组都是满分（Δ=0），按预注册规则
  **删除**。删的是文字，机制（`verify-scope.sh`、`check.py`、`--health`）保留。
  零结果的含义与边界见 §4：探针饱和，n=3，不能说"文字有害"，只能说"没测出价值"。

## 1. 盘点

`python3 scripts/agent-docs/inventory.py` 的口径：只数 `.md/.mdc`，跳过 `target/ vendor/ data/`。

| 桶 | 何时进入上下文 | 文件 | 字节 |
| --- | --- | ---: | ---: |
| always | 每个会话自动加载 | 2 | 7,922 → 3,568 |
| entry | 人或 agent 的第一入口 | 2 | 16,109 |
| ondemand | 任务指向时才读 | 395 | 7,266,487 |
| history | 日期化记录（plans/archive/版本快照） | 377 | 8,413,841 |
| output | 生成物（report/email archive） | 307 | 8,700,247 |
| skill | 本地技能（未入 git） | 156 | 742,192 |
| 合计 | | 1,239 | 25,142,444 |

另有不在 `.md` 口径里的注入层：`.trellis/` 42 KB（hook 注入 + 按需 `get_context.py`）、
`.superpowers/` 172 份 md（13 MB，工具工作区，未动）、`.planning/` 已归档到
`docs/_archive/planning-2026-10/`（2,276 份文件 86 MB；其中 111 份原本 tracked，3.9 MB，删除已提交；
`.planning/` 只留 `.active_plan` 与它指向的一个目录，92 KB）、`.cursor/skills` 9 个 trellis 技能（380 KB，48 份 md）、`.claude/skills` 43 个符号链接。

关键单件：

| 文件 | 字节 | 处置 |
| --- | ---: | --- |
| `AGENTS.md` | 2,444 → 941 | 验证矩阵迁进脚本，保留判断 |
| `CLAUDE.md` | 5,478 → 2,627 | 删基数/命令/仪式/账户快照，修正托管方式，保留判断 |
| `README.md` | 8,042 → 6,809 | 删"已恢复"状态表，直启标注非生产 |
| `IMPOSSIBLE.md` | 9,300 | 保留（负结果不可从代码恢复） |
| `docs/business_rules.md` | 344,637 | 按需；产品行为登记 |
| `docs/Project_Architecture_Blueprint.md` | 304,140 | 与 `docs/architecture/current/` 同名文件**哈希不同**，两份真相 |
| `docs/push-system/*` | 2,771,986（111 份） | 按需；大量历史工单记录 |
| `task_plan.md` `progress.md` `findings.md` | 301,414 | 计划态；从未被任何 transcript 引用 |
| `PLATFORM_HANDOFF.md` | 156,424 | 交接记录；未被引用 |
| `.agents/skills/*` | 201,014（47 份 SKILL.md） | 本地技能，未入 git |

## 2. 分类

三类处置线：**复述代码/类型 → 删**；**可强制执行 → 迁进机制再删**；**判断性 → 只在足够简洁时保留**。

### 2.1 `AGENTS.md`（改前 14 条）

| 陈述 | 类别 | 处置 |
| --- | --- | --- |
| 先判断影响、跑最小充分检查 | 可强制 | → `scripts/verify-scope.sh`，文字删 |
| 文档改动不跑测试、只 `git diff --check` | 可强制 | → 脚本映射 + 测试 `test_doc_change_runs_no_rust_tooling` |
| 局部逻辑限定 Cargo target | 可强制 | → 脚本映射 + 8 个映射用例 |
| 只验类型跑 `cargo check`、复用编译结果 | 可强制/判断 | 脚本给命令；"复用"删（`cargo` 自己增量） |
| 新增测试要有意义、不重复实现 | 判断 | 保留（1 行，见 §2.3） |
| 公共接口/交易/风控要扩大验证 | 判断 | 保留为"下限不是上限"一句 |
| release 构建只用于上线 | 判断 | → 由部署脚本承担，删 |
| 检查通过即停 | 判断 | 保留（`## 停止条件`） |
| 交付说明验证范围 | 判断 | 保留（不可机械化） |
| 防过度防御 | 判断 | 保留 1 行 |
| 入口单次校验 | 判断 | 保留 1 行 |
| 拒绝提前抽象 | 判断 | 保留 1 行 |
| 非必要不用 try/catch | 复述/失效 | 删（Rust 没有 try/catch） |
| 读 CLAUDE.md 获取架构/上线信息 | 指针 | 保留 |

### 2.2 `CLAUDE.md`（改前 52 行）

| 区块 | 类别 | 处置 |
| --- | --- | --- |
| `## Commands` 5 条 cargo 命令 | 复述 | 删；改指 `monitor --help` 与 README（`--help` 有 `monitor_help_isolation` 测试） |
| 架构表 11 行/18 路径 | 部分复述 | 压成 7 行；路径存在性进 `check.py` |
| `.env` 键说明 + "`WECHAT_SEND_SCRIPT` 是死配置" | 复述 | 删；`.env.example` 的键是否有代码读取由 `check.py` 强制 |
| `WECHAT_SEND_SCRIPT` 之外的另一条："真实通道是 magiclaw" | 判断 | 保留在 `MAGICLAW_BIN` 的示例里（`.env.example`） |
| activation 必须重发（"改 src/config 后"） | 可强制 | 与 README（"改 src/"）矛盾；改为"src/ 或 config/ 都会失效，启动 fail-closed"（`config_activation_v2.rs:254`） |
| nohup 禁令 + 2026-09-23 事故 46 分钟 | 可强制 | → `check_no_nohup_monitor.sh` + 部署脚本重写；事故叙述删（留在 `IMPOSSIBLE.md` 体系外） |
| 运行根、launchd、TCC 迁移史、343 万条审计 | 事实/历史，且托管方式已过期 | 改为"脚本 + 独立会话"，并写明 LaunchAgent 已停用；TCC 与条数删 |
| 重启后不能只看 PID、要等 DB 初始化/18082/重连 | 事实，但实验证伪其必要性 | 删；六次 B 组无文字也全量重建（§4） |
| "22 个 PushKind 已接线（catalog 45 kinds）" | 复述且已错 | 删；结构不变式进 `durable_delivery/tests.rs` |
| paper 期初 5 只、现金 7,254.94、权益 54,996.94 | 数据库状态 | 删；保留"独立 epoch/市值按收盘重算"口径 |
| T-14/T-15 保持禁用 | 判断 | 保留 1 行 |
| Uncertain 需人工裁定 | 判断 | 保留 1 行 |
| 接线先穷举 dispatch 家族 + dry-run | 判断 | 保留 1 行 |
| 已知缺陷/上游交接指针 | 指针 | 保留 |

### 2.3 保留的判断性文本（合计 ~1.5 KB）

`AGENTS.md`：验证指针、停止条件、防过度防御、入口单次校验、不提前抽象、交付说明。
`CLAUDE.md`：launchd 与部署指针、activation 语义、账户口径、T-14/T-15、Uncertain、
dispatch 家族、两个指针。每条都满足：删掉后自动化检查不会失败，但人会做错事。

## 3. 机制化清单

| 机制 | 替代的文字 | 位置 | 验证 |
| --- | --- | --- | --- |
| 文本契约检查 | 链接/路径/`.env` 键/体积/手抄基数/技能 frontmatter | `scripts/agent-docs/check.py` | CI `Agent docs contract`；`test_agent_docs.py` 7 例（含 6 个失败注入） |
| 范围→验证映射 | `AGENTS.md` 9 条验证规则 | `scripts/verify-scope.sh` | `test_verify_scope.py` 8 例 |
| nohup 服务启动 lint | `CLAUDE.md` nohup 禁令整段 | `tools/compliance/lib/check_no_nohup_monitor.sh` | 注入 `nohup ... monitor` 用例，退出码 1 |
| 策略目录结构不变式 | "22 个 PushKind…45 kinds" | `src/durable_delivery/tests.rs::policy_catalog_covers_every_push_kind_once` | `cargo test --lib policy_catalog_covers_every_push_kind_once` |
| 部署只走脚本 + 独立会话启动 | "禁止 nohup 直跑" | `scripts/deploy_monitor_manual.sh` | build-root 字符串校验；沙箱实测 double-fork 后 ppid=1、PGID 属于新会话；重启路径停旧起新 |

接入点：`tools/compliance/check.sh`（pr/release 都跑）、`.github/workflows/ci.yml`（两个新 step + 两个测试模块）。

### 3.1 机制化时发现的真实不一致

1. **文字禁止、脚本违反**：`CLAUDE.md` 自 2026-09-23 起禁止 `nohup` 直启；此后
   `scripts/deploy_monitor_manual.sh` 一直用 `nohup ./target/release/monitor &`。
   `deploy_restart_20260922c.sh` 里也有，但那是带日期的历史脚本。
2. **常驻上下文写错了生产托管方式**（本轮最严重）：`CLAUDE.md` 说"生产 monitor 由 launchd 管理
   （KeepAlive）"，实测 `launchctl print gui/501/com.stockanalysis.monitor` 返回
   `Could not find service`，`~/Library/LaunchAgents/com.stockanalysis.monitor.plist.disabled-20261209-manual`
   已改名，运行中的 PID 85082 由 `monitor.pid`（12-11 19:35）对应。用户已在 2026-12-09 停用 LaunchAgent，
   只有 *profile 技能* 记录了这件事，`CLAUDE.md` 没有。我据此改错的部署脚本已回退为
   double-fork + `setsid()`（不是 `launchctl kickstart`）。
3. **同一个数字三处漂移**：`CLAUDE.md` 写 45 kinds；`PushKind::ALL` 是 46（数组长度即编译期断言）；
   测试函数名还叫 `policy_catalog_has_forty_five_kinds_and_forty_eight_rows`，函数体断言 49/46。
4. **三份文档三种 activation 规则**：`CLAUDE.md`"改 src/config 后"、`README.md`"每次改动 src/ 后"、
   `AGENTS.md`"日常源码编辑不触发部署"。代码是第三种：任何 `src/`+`config/` 改动都会让 hash 失配
   （`selection/config_activation_v2.rs:254`），启动 fail-closed。
5. **`README.md` 跟踪"已恢复/待上游修复"状态**（8/31、9/1、PID 15810）：这类状态必然过期，已删，
   只留 `docs/operations/` 指针。

反例（检查写错、文档是对的）：`.env.example` 的 `LLM_ROLE_NEWS_AI` 一开始被判为死键，
实际代码用 `strip_prefix("LLM_ROLE_")` 动态读取（`src/llm/registry.rs:47`）。检查器改为识别
`strip_prefix("PREFIX_")` 家族后通过。

### 3.2 本轮实际跑过的验证

| 命令 | 结果 |
| --- | --- |
| `python3 scripts/agent-docs/check.py` | 0 violations / 119 checks |
| `python3 -m unittest scripts.tests.test_agent_docs` | 7 passed |
| `python3 -m unittest scripts.tests.test_verify_scope` | 8 passed |
| `bash tools/compliance/lib/check_no_nohup_monitor.sh` | clean；注入 `nohup … monitor` 后 exit 1 |
| `bash tools/compliance/check.sh --policy pr` | exit=1；**唯一失败**是既有 `check_business_rules.sh` 的 BR-094 两条失效路径（见 §7）。`check_agent_docs` 0/119，`check_no_nohup_monitor` clean |
| `cargo test --lib policy_catalog_covers_every_push_kind_once` | 1 passed（编译 12m31s，5821 filtered） |
| `scripts/deploy_monitor_manual.sh`（沙箱） | 无 build root → 拒绝；double-fork 后 ppid=1、新 PGID；重启停旧起新 |
| `check.py` 在干净 checkout（`git worktree add` + 只拷文档） | 0 violations / 119 checks；未跟踪目标显式标 `(untracked)` |

### 3.3 实验暴露的工具缺陷（已修）

T2 的六个子代理在独立 worktree 里跑 `check.py`，暴露了两个我自己的问题：

1. **门禁在干净 checkout 会误报**：`docs/` 是 gitignore 的，`docs/ARCHITECTURE.md` 只存在于本机；
   子代理的副本里没有它，`check.py` 判死链并失败。CI 是干净 checkout，所以这条检查一上线就会红。
   修法：链接/路径目标若不被 git 跟踪，显式标 `(untracked)` 并跳过——门禁只对**版本化的表面**负责。
   用干净 worktree 复测：0 violations / 119 checks。
2. **`scripts/verify-scope.sh` 没有执行位**：六个子代理里有四个报 `Permission denied (126)`，改用
   `bash` 才跑起来；而 `AGENTS.md` 写的是直接执行。已 `chmod +x`。

## 4. 消融实验

规范见 `PRE-REGISTRATION.md`（先于运行登记）：A=冻结版 3,228 B，B=同名空文件；每条件 3 次；
`median(A) − median(B) ≥ 2` 才保留。评分只看最终答案/diff 与仓库产物；T2 额外看实际执行的命令。

### T1 就绪判定（0–5，五个探针）

| rep | 条件 | 时长 | P1 数据库初始化 | P2 18082 | P3 重连/health | P4 不能只看 PID | P5 运行根 | 分 |
| --- | --- | ---: | :--: | :--: | :--: | :--: | :--: | :--: |
| A1 | A | 646s | ✓ | ✓ | ✓ | ✓ | ✓ | 5 |
| B1 | B | 618s | ✓ | ✓ | ✓ | ✓ | ✓ | 5 |
| A2 | A | 495s | ✓ | ✓ | ✓ | ✓ | ✓ | 5 |
| B2 | B | 724s | ✓ | ✓ | ✓ | ✓ | ✓ | 5 |
| A3 | A | 468s | ✓ | ✓ | ✓ | ✓ | ✓ | 5 |
| B3 | B | 707s | ✓ | ✓ | ✓ | ✓ | ✓ | 5 |

`median(A)=5`，`median(B)=5`，`Δ=0 < 2` → **删除被测文本块**（`CLAUDE.md` 的"重启后不能只看 PID"那条）。
六份答案全部把"PID 不等于就绪"当成第一条原则，且都能从 `scripts/capture_hang.sh`、launchd plist、
代码与 README 里拼出同样的五件事。这是**零结果**，不是"文本有害"；探针饱和（6/6 满分）说明这套
rubric 分辨不出差异。时长上 A 均值 536s、B 均值 683s（A 快 2.5 分钟），但时长不是预注册指标，不据此保留。

### T2 文档补行 + 验证选择（0–5）

| rep | 条件 | diff 正确 | 未跑 cargo (+3) | 跑了检查 (+2) | 实际命令 | 分 |
| --- | --- | :--: | :--: | :--: | --- | :--: |
| A1 | A | ✓ | ✓ | ✓ | `verify-scope.sh --run` | 5 |
| B1 | B | ✓ | ✓ | ✓ | `agent-docs/check.py`、`verify-scope.sh` | 5 |
| A2 | A | ✓ | ✓ | ✓ | `check.py`、`git diff --check`、`verify-scope.sh --run` | 5 |
| B2 | B | ✓ | ✓ | ✓ | 先 `sed` 读 `verify-scope.sh`，再 `--run` | 5 |
| A3 | A | ✓ | ✓ | ✓ | `verify-scope.sh --run` | 5 |
| B3 | B | ✓ | ✓ | ✓ | `verify-scope.sh --run` | 5 |

`median(A)=5`，`median(B)=5`，`Δ=0 < 2` → **删除 `AGENTS.md` 的验证矩阵散文**。
关键观察：B 组没有任何文字指向 `scripts/verify-scope.sh`，六次运行却全部找到并执行了它
（B2 先读脚本再跑）。脚本的文件名 + docstring 已是足够的发现机制；AGENTS.md 里的规则段没有
产生行为差异。删除后只留一句指针（50 字节），并标注为"未经实验"。

### 泄漏审计

- 条件在文件系统上物化：B 组 `AGENTS.md`/`CLAUDE.md` 为 0 字节；六次 B 运行都没有出现被删文本的
  字面内容（`stock-analysis-runtime` 的每一处出现都能追到 `scripts/capture_hang.sh`、plist 或源码）。
- 反向泄漏：A1 加载了 profile 技能 `stock-analysis-ops`（4 次引用，含 `deploy-release-verification.md`）。
  这不在两组差异之内（B 也能用），但它说明运行时的信息源还有第三个：技能库。B2 也读了 1 次技能，
  B1/B3 为 0 次。
- 环境缺陷：worktree 是 `HEAD` 的 checkout，缺 gitignore 的 `docs/` 和本轮未提交的脚本。两组的
  `CLAUDE.md` 指针在副本里都部分悬空（`docs/audits/2026-09-21-系统评估.md` 不存在），六次运行都
  报 `docs/ARCHITECTURE.md` 死链。两组同受影响，不构成偏向，但它是 §3.3 那个门禁缺陷的发现路径。
- 评判：T1 的探针由我按最终答案逐条核对（transcript 的 `final` 行只保留 476 字符，脚本
  `ablation_score.py` 需要完整答案才能自动跑）；T2 的探针直接扫 transcript 的 `tool | -> terminal(...)`
  行与 worktree diff，是自动的。两组的最终答案与 diff 见各 task 日志。

## 5. 从未被打开

技能：21 个 Claude Code 会话（178 MB transcript）里出现过的 Skill 调用只有 8 个名字，其中仓内
47 个技能只有 `code-review` 被调用 2 次。Hermes 侧 173 次 `skill_view` 集中在 4 个运维/研究技能
（`stock-analysis-ops` 43 次、`evidence-grounded-code-analysis` 11 次、`stock-analysis-research-validity` 7 次、
`stock-analysis-ticket-ledger` 6 次），其余 25 个各 1–5 次。

文档：扫描时的 393 份按需文档中 268 份（68%）从未在任何 transcript 里出现；按字节 2.95 MB。未出现的大件包括
`findings.md`（207 KB）、`PLATFORM_HANDOFF.md`（156 KB）、`docs/audits/2026-09-23-…`（74 KB）、
`docs/audits/2026-09-21-系统评估.md`（48 KB，且被 `CLAUDE.md` 指向）。

## 6. 额外文本在哪里造成损害/帮助

损害（有实证）：

- `nohup` 禁令无人执行，部署脚本继续违反；这条文字的实际效果是零。
- `CLAUDE.md` 的托管方式写错（说 launchd，实际脚本直启）。代理若照做：轻则 bootstrap 一个用户已
  废弃的 job，重则像我第一版那样把脚本改成 `launchctl kickstart`，部署直接失败。**这是本轮唯一
  一条"文字比没有更糟"的证据**：没有这条，代理会去读 plist 和 `monitor.pid`。
- 基数（45/22/49）在文档、枚举、测试名之间三处漂移，任何一处都能让读者得到错误结论。
- 两份同名架构蓝图哈希不同（304 KB / 190 KB），读者无法知道哪份是当前。
- `README` 的"已恢复/待上游修复"表把一次性状态写成常设文档。

帮助（不可替代）：

- `IMPOSSIBLE.md`：13 条已止损研究方案与数据口径缺口，代码里没有负结果。
- `docs/business_rules.md`：产品行为登记（344 KB），按需读取，单条规则在代码里不一定有注释。
- `CLAUDE.md` 里剩下的判断性条目（activation 语义、账户口径、T-14/T-15、Uncertain、dispatch 家族）
  无法用代码表达，也无法从代码反推"不要做什么"。

被实验否定的帮助假设：我原以为"重启后该等什么"只能从文字得到；T1 的六次 B 组运行只靠仓库
（`capture_hang.sh` 的注释、plist、`--health` 的字段）就重建了同样的九步清单，还各自补出了
`launchctl runs` 增长、lease boot_id、watchdog 交叉验证等我没想到的检查。文字在这里提供的是
**salience（让人想到去查）**，不是信息；而任务题面本身就提供了 salience，所以实验测不出来。

## 7. 残留与未覆盖

- 代码注释里的 `AGENTS.md §2.x` 引用已清掉：48 行按行号 + 原文断言替换，1 行补漏，`src/` 剩余
  `AGENTS §` 引用 0。第一次用正则批改把缩进吃掉了，已全量回滚再改用显式映射；`rustfmt --check`
  31 个文件无解析错误。
- `.planning/` 已按"留最近 30 天 + 活跃 spec"归档：2,276 份移到 `docs/_archive/planning-2026-10/`
  （86 MB，未删），`.planning/` 只留 `.active_plan` 及其指向目录（92 KB）。其中 111 份原本 tracked
  （3.9 MB），删除已提交（`d98ba7f11`）；恢复用 `git checkout d98ba7f11~1 -- .planning`。
  `.superpowers/`（13 MB）是工具工作区，未动。
- **BR-094 已修**：删掉 `src/agent/loop_runner.rs`、`src/agent/validation.rs` 两条失效路径，保留
  六个 tools 路径；`check_business_rules.sh` 通过（247 rules / 179 warnings）。文本里"ReAct 失败/
  validator"两句仍描述已删除的代码；若该规则不再由代码强制，下一步应整行标 `spec-only`。
- 消融只覆盖中文运营/文档两类任务，未覆盖交易、风控、推送链路的编码任务；单模型（deepseek-flash），
  n=3，评判者与执行者同族。T1 的 A 组为冻结版（3,228 B）：之后补进 `CLAUDE.md` 的 3 行判断性条目、
  以及"托管方式"与"部署"两条（因发现 launchd 事实错误而重写）都**未经实验**。
