#!/usr/bin/env python3
"""账户级持续性：训练期（2021Q4–2024Q3）超额 → 测试期（2024Q4–2026Q3）超额。

不是完整组合回测；先回答“选账户”有没有样本外信息。
"""
from __future__ import annotations

import csv
import statistics
from collections import defaultdict
from pathlib import Path

ROWS = "data/sec_holders/account_roundtrips.csv"
TRAIN_END = "2024-09-30"
TEST_START = "2024-12-31"


def main():
    rows = list(csv.DictReader(open(ROWS, encoding="utf-8-sig")))
    for r in rows:
        r["excess500"] = float(r["excess500"]) if r["excess500"] not in ("", "None") else None
        r["net_return"] = float(r["net_return"])
    train = defaultdict(list)
    test = defaultdict(list)
    for r in rows:
        if r["excess500"] is None:
            continue
        if r["entry_report"] <= TRAIN_END:
            train[r["holder"]].append(r["excess500"])
        elif r["entry_report"] >= TEST_START:
            test[r["holder"]].append(r["excess500"])

    scored = []
    for h, xs in train.items():
        if len(xs) >= 6:
            scored.append((h, len(xs), statistics.mean(xs), statistics.median(xs)))
    scored.sort(key=lambda x: -x[2])
    print(f"accounts with >=6 train trades: {len(scored)}")
    if not scored:
        return
    q = max(1, len(scored) // 5)
    top = {x[0] for x in scored[:q]}
    bottom = {x[0] for x in scored[-q:]}

    def agg(group, label):
        vals = [v for h in group for v in test.get(h, []) if v is not None]
        if not vals:
            print(label, "no test trades")
            return
        print(f"{label}: accounts={len(group)} test_trades={len(vals)} "
              f"mean_excess={statistics.mean(vals):.2%} median={statistics.median(vals):.2%} "
              f"hit={sum(1 for x in vals if x > 0)/len(vals):.1%}")

    agg(top, "train top quintile")
    agg(bottom, "train bottom quintile")
    all_vals = [v for xs in test.values() for v in xs if v is not None]
    print(f"all test: n={len(all_vals)} mean_excess={statistics.mean(all_vals):.2%} "
          f"median={statistics.median(all_vals):.2%} hit={sum(1 for x in all_vals if x > 0)/len(all_vals):.1%}")

    out = Path("data/sec_holders/account_persistence.csv")
    with out.open("w", newline="", encoding="utf-8-sig") as f:
        w = csv.writer(f)
        w.writerow(["bucket", "accounts", "test_trades", "mean_excess", "median_excess", "hit"])
        for label, group in (("top", top), ("bottom", bottom)):
            vals = [v for h in group for v in test.get(h, []) if v is not None]
            w.writerow([label, len(group), len(vals),
                        statistics.mean(vals) if vals else None,
                        statistics.median(vals) if vals else None,
                        sum(1 for x in vals if x > 0) / len(vals) if vals else None])
    print("wrote", out)


if __name__ == "__main__":
    main()
