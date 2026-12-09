# 社保资金流策略验收标准 v1

状态：研究候选；以下全部通过前不进入实盘。

**当前判定（2026-12-04，5 年更新）：standalone long-only No-Go。** 20 个季度、5,710 个可见往返：平均净超额 -1.82%、中位 -4.99%、超额胜率 40.7%；社保 -2.07%、基本养老 -2.69%、养老金产品 +2.15% 但中位 -2.08%。账户级 top 20% 测试期平均超额 +1.15%、中位 -1.58%，不足以独立成策略。详见 `docs/research/sec_holders/account-flow-5y-report.md` 与 `IMPOSSIBLE.md` 第 13 条。

## 1. 数据完整性（自动测试）

- [x] 8 个报告期，每期 detail 行数 = 东财汇总 `HOULD_NUM` 合计
- [x] 无重复 `(report_date, code, holder_code)`
- [x] `holder_event` 7,032 条；`report_date > prev_report_date`
- [x] 行业映射 1,435/1,435
- [x] 前十大流通股东 8 期 × 1,435 = 11,480 份，0 缺失
- [x] 原始响应字节 + sha256 manifest

测试：`python3 -m unittest discover -s scripts/sec_holders -p 'test_*.py' -v`

## 2. 信号可复现

- [x] `multi_new` / `multi_new_genuine` / `multi_new_rank` 计数可从原始 detail + top10 重算
- [x] genuine 定义：Q3 持股 > Q2 第 10 名门槛 × (1 + bonus_per_share)
- [x] rank 定义：Q3 持股 ≤ 门槛，单独列，不并入 genuine
- [x] 送转 bonus 来自主库 `corporate_action`，Q2 后至 Q3
- [x] 不使用未来数据：门槛只用上一报告期

## 3. 回测真实性

- [ ] 个股 `UPDATE_DATE` 次日开盘入场（当前日历回测用 cohort 最后披露日 + 1，需补个股级）
- [ ] T+1、涨停/停牌不可买、ST/次新剔除
- [ ] 20 日日均成交额 ≥ 5,000 万
- [ ] 成本 0.11% 往返 + 0.1% 滑点
- [ ] 基准：中证 500 / 中证 1000 / 行业×规模
- [ ] 报告绝对收益、净超额、最大回撤、胜率、换手、容量

已跑：`calendar_backtest.py`（cohort 最后披露日 +1，close-to-close）与 `event_time_index.py`（个股 UPDATE_DATE，close-to-close）；未用开盘价，未做精确 T+1 可成交性模拟。结论已足以判定 standalone long-only No-Go。

## 4. 样本外

- [ ] 2025Q1–2025Q4 训练，2026Q1–2026Q3 样本外
- [ ] genuine 组 10 日净超额 > 0
- [ ] cluster t ≥ 2
- [ ] rank 占比 < 50%
- [ ] 至少 20 个 cohort（当前 7 个，需扩 2021Q4–2024Q3）

## 5. 纸面盘

- [ ] 2026 年报 + 2027Q1 两个季度，按规则生成候选
- [ ] 净超额 > 0，cluster t ≥ 2
- [ ] 最大回撤 < 15%
- [ ] 单票/行业/成交额约束未触发异常

## 6. Tier A

- [ ] 20 只票巨潮 PDF 逐字段核对，零误差
- [ ] 公告时间替代东财 `UPDATE_DATE`
- [ ] `AnnouncementDocument` Gate A 通过

## 7. Go / No-Go

**当前：No-Go（standalone long-only）。** 第 3/4 项未通过；不进入纸面盘。

- Go：1–6 全部通过，纸面盘两个季度净超额 > 0 且 cluster t ≥ 2。
- No-Go：样本外净超额 ≤ 0，或 rank 占比 ≥ 50%，或最大回撤 ≥ 15%，或 Tier A 核对有误差。
- 降级：若只有 buy_id/sell_id 的 5 日 long-short 有效，而 long-only genuine 失效，则降级为“回避 sell_id”的 overlay，不作为独立多头——本项已复核：long-only overlay 也未跑赢中证 500，降级路径同样失败；只剩需要融券的 long-short。
