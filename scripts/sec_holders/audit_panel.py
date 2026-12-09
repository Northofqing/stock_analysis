#!/usr/bin/env python3
"""8 期面板完整性审计：列表 vs 明细 vs 前十大。"""
from __future__ import annotations

import json
import sqlite3
from collections import Counter, defaultdict
from pathlib import Path

RAW = Path("data/sec_holders/raw")
DATES = ["2024-12-31", "2025-03-31", "2025-06-30", "2025-09-30",
         "2025-12-31", "2026-03-31", "2026-06-30", "2026-09-30"]


def main():
    print(f"{'date':<12} {'list':>5} {'hould':>6} {'detail':>6} {'holders':>7} {'missing':>7} {'top10':>5} {'upd':>5}")
    for date in DATES:
        rows = []
        for p in sorted((RAW / "list" / date).glob("page-*.json")):
            rows += json.loads(p.read_text()).get("data") or []
        codes = {str(r.get("SECURITY_CODE")) for r in rows}
        hould = sum(int(r.get("HOULD_NUM") or 0) for r in rows)
        detail = 0
        holders = set()
        have = set()
        for p in sorted((RAW / "detail" / date).glob("*.json")):
            have.add(p.name.split("-page-")[0])
            d = json.loads(p.read_text())
            if isinstance(d, list):
                continue
            data = d.get("data") or []
            detail += len(data)
            for r in data:
                holders.add(r.get("HOLDER_CODE"))
        missing = len(codes - have)
        top10 = 0
        upd = 0
        for p in sorted((RAW / "top10" / date).glob("*.json")):
            top10 += 1
            try:
                d = json.loads(p.read_text())
            except Exception:
                continue
            if any(r.get("UPDATE_DATE") for r in (d.get("result") or {}).get("data") or []):
                upd += 1
        print(f"{date:<12} {len(codes):>5} {hould:>6} {detail:>6} {len(holders):>7} {missing:>7} {top10:>5} {upd:>5}")


if __name__ == "__main__":
    main()
