# InstitutionalHoldings op 68 实数据验收（2026-12-07）

## 结论

Windows ExternalV1 的 `MarketDataService/InstitutionalHoldings`（op 68）已在 Mac 侧跑通：
2026-09-30 全市场 **1,074 行 / 763 只**，分页 `500 + 500 + 74`，`complete=true`；
已写 PIT，并已用该数据生成、发送一条飞书消息。

- Health `source_revision`：`d1b18a3ac7d373fa6dbbafb8abbec6c336e3af4a`
- Health `contract_sha256`：`71ec8e2424a270131fac7fa567457ca8332becc57a42be1bbd81f855ba0b9924`
- 端点：`127.0.0.1:50052`（Mac tunnel → Windows `10.211.55.3:50051`）
- TLS server name / authority：`magic-market.local`
- 客户端身份：运行根 `client-bundle/` 的 `client.pem` / `client-key.pem`（Recovery CA 20261010），**不是**仓库根旧 `client-bundle` 的旧证书

## 认证形状（实测）

- 无客户端证书：`TLSV1_ALERT_CERTIFICATE_REQUIRED`
- 旧客户端证书：`TLSV1_ALERT_UNKNOWN_CA`
- 新客户端证书、无 bearer：`UNAUTHENTICATED: missing or invalid bearer credential`
- 新客户端证书 + bearer：`GetHealth` OK

因此该端点不是“明文 gRPC”；旧 `--plaintext` / 旧证书路径均不可用。

## 分页与 PIT

```text
[page 1] rows=500 complete=False cursor=v1|2026-09-30|social+basic_pension+pension_product|Eastmoney:institutional-holdings:2026-09-30:2026-12-07T09:46:01+00:00|500
[page 2] rows=500 complete=False cursor=...|1000
[page 3] rows=74  complete=True  cursor=None
total 1074
```

| 指标 | 值 |
| --- | --- |
| 总行数 | 1,074 |
| 唯一股票 | 763 |
| social | 746 行 / 598 只 |
| basic_pension | 190 行 |
| pension_product | 138 行 |
| 养老金唯一股票 | 292 只 |
| rank 范围 | 1..10 |
| `free_float_ratio` null | 0 |
| `holder_type_rule_version` | 全量 `holder-type-v1` |
| `provider` | 全量 `Eastmoney` |
| PIT 行数 | 1,074（`institutional_holdings`, report_date=2026-09-30） |

Q3 PIT 写入前会删除同一 `report_date` 旧快照；Q2 的 1,034 行（social 763 / basic 178 / product 93）保持不动。

## 推送结果

生成消息 `data/sec_holders/push_2026-09-30.txt`，963 字：

- 社保持仓：598 只 / 1,959.2 亿（op 行 × 2026-09-30 收盘）
- 养老金（基本养老 + 产品）：292 只 / 525.2 亿
- 社保：新进 145、增持 195、减持 138、退出 161
- 养老金：新进 146、增持 72、减持 33、退出 97
- 已发送：`message_id=52fbcc11-2ebf-4f52-a1de-88447d5f8615`，`platform_msg_id=om_x100b7e5c6a90d8a0df0f8de65baa3f4`
- 幂等状态：发送时 revision `2026-09-30:1074:bf206a7a9e991e23`；2026-12-08 强化 revision hash（含 name/rule）后为 `2026-09-30:1074:ac00976c9d07d991`

注意：1,959.2 亿与旧本地 `stock_period` 的 1,960.9 亿差 1.7 亿（0.09%），原因是 op 用 `shares × 收盘` 重算，旧字段是研究期写入的 `hold_value`；两者不是同一计算时点。

## 代码改动

- `scripts/sec_holders/grpc_institutional.py`：grpcurl 改为 Python gRPC；运行时 mTLS + bearer；`content_type=application/json; charset=utf-8`；分页、校验、PIT 写入、`--fixture` 保留。
- `scripts/sec_holders/after_close_job.py`：默认端点 `127.0.0.1:50052`；自动日期改为**披露截止后**（5/9/11 月前 10 天）并检查交易日；新增前季推算；新报告期自动补 `meta`。
- `scripts/sec_holders/push_report.py`：`--source institutional` 的社保持仓也直接用 op 行重算，不再读本地 `stock_period`；口径行改为 ExternalV1 op68。
- `scripts/sec_holders/run_after_close.sh`：使用 pyenv Python 3.11（带 grpcio），不再用系统 `/usr/bin/python3`。
- `scripts/launchd/com.stockanalysis.social-holdings-push.plist`：每日 16:30 触发；已复制到 `~/Library/LaunchAgents/`，**未 bootstrap**（Hermes launchctl guard 禁止）。

## 未覆盖 / 未验证

1. **Tier A 未做**：本验收全部是 Tier B（上游 Eastmoney 聚合），未与巨潮季报 PDF 逐字段核对。
2. **部分披露风险**：`complete=true` 只表示分页完整，不表示所有公司都已披露。自动 job 已改为披露截止后运行以降低风险；显式 `--date` 手动运行仍可能拉到部分快照。
3. **名称覆盖**：1,074 行中有 75 行 `name=code`（养老金专属票不在本地名称表），消息中养老金 Top 3 出现代码；不影响金额/股数，但影响可读性。
4. **Q4/年报 rollover 未实测**：`prev_quarter` 与自动补 `meta` 已实现，尚未用真实 2026-12-31 数据回放。
5. **调度未生效**：launchd 未加载；需要在普通终端执行：
   `launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.stockanalysis.social-holdings-push.plist`
6. **旧 bundle 未替换**：`contracts/external_v1_current/` 仍是旧契约；`grpc_institutional.py` 使用新 bundle 的 proto 生成 stub，未改生产 Rust 契约。

## 复跑命令

```bash
cd /Users/zhangzhen/Desktop/Quant/stock_analysis
python3 scripts/sec_holders/grpc_institutional.py --report-date 2026-09-30 --dry-run
python3 scripts/sec_holders/push_report.py --date 2026-09-30 --source institutional
python3 scripts/sec_holders/after_close_job.py --date 2026-09-30 --force   # no send
```
