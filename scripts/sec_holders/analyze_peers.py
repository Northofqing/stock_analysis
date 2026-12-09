#!/usr/bin/env python3
"""社保 vs QFII/保险：同一批 760 只股票上的行业变动对照（v2）。

关键修正（2026-12-04）：
- 公募基金 Q3 列表覆盖不完整（大票基金数 -32%~-41%、总股数 -49%），
  不能当 Q3 流量基准；本脚本把基金只作“覆盖率诊断”，不进入 peer_delta。
- delta 用 TOTAL_SHARES(Q3) - TOTAL_SHARES(Q2)，不用 HOLDCHA_NUM，避免口径歧义。
- 社保 active 只含 Q2/Q3 都可见的组合；new/exit 单独列，并给出区间：
    lower = active - exit_value
    upper = active + new_value
"""
from __future__ import annotations

import argparse
import csv
import json
import sqlite3
from collections import defaultdict
from pathlib import Path

MAIN_DB = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"
PIT_DB = "data/sec_holders/sec_holders_pit.sqlite"
AS_OF = "2026-09-30"
PREV = "2026-06-30"
TYPES = {"1": "fund", "2": "qfii", "3": "social", "5": "insurance"}


def fnum(x) -> float:
    try:
        return float(x)
    except (TypeError, ValueError):
        return 0.0


def load_close(codes: set[str]) -> dict[str, float]:
    con = sqlite3.connect(f"file:{MAIN_DB}?mode=ro", uri=True)
    out: dict[str, float] = {}
    q = "select code, date, close from stock_daily where date <= ? and code in ({}) order by code, date".format(
        ",".join("?" for _ in codes)
    )
    for code, date, close in con.execute(q, [AS_OF, *sorted(codes)]):
        if close is not None:
            out[code] = float(close)
    con.close()
    return out


def load_peer(raw: Path, typ: str, date: str) -> dict[str, dict]:
    out: dict[str, dict] = {}
    for p in sorted((raw / "peers" / typ / date).glob("page-*.json")):
        d = json.loads(p.read_text())
        for r in d.get("data") or []:
            code = str(r.get("SECURITY_CODE"))
            if not code:
                continue
            x = out.setdefault(code, {"name": r.get("SECURITY_NAME_ABBR"), "shares": 0.0,
                                      "value": 0.0, "n": 0})
            x["shares"] += fnum(r.get("TOTAL_SHARES"))
            x["value"] += fnum(r.get("HOLD_VALUE"))
            x["n"] += int(fnum(r.get("HOULD_NUM")))
    return out


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--raw", default="data/sec_holders/raw")
    ap.add_argument("--pit", default=PIT_DB)
    ap.add_argument("--out", default="data/sec_holders/peer_comparison.csv")
    args = ap.parse_args()

    con = sqlite3.connect(args.pit)
    con.row_factory = sqlite3.Row
    ind = {r["code"]: r["industry_l1"] or "未分类" for r in con.execute("select * from industry_map")}
    events = list(con.execute("select * from holder_event where report_date='2026-09-30'"))
    codes = set(ind)
    close = load_close(codes)

    peers = {name: {c: x for c, x in load_peer(Path(args.raw), typ, AS_OF).items() if c in codes}
             for typ, name in TYPES.items()}
    peers_q2 = {name: {c: x for c, x in load_peer(Path(args.raw), typ, PREV).items() if c in codes}
                for typ, name in TYPES.items()}

    bounds = {}
    bp = Path("data/sec_holders/bounds.csv")
    if bp.exists():
        with bp.open(encoding="utf-8-sig") as f:
            bounds = {r["industry_l1"]: r for r in csv.DictReader(f)}

    # 覆盖率诊断
    print("peer coverage on the 760-code social universe:")
    for name in ("fund", "qfii", "social", "insurance"):
        q3 = peers[name]
        q2 = peers_q2[name]
        both = set(q3) & set(q2)
        print(f"  {name:<9} q3={len(q3):>4} q2={len(q2):>4} both={len(both):>4} "
              f"v3={sum(x['value'] for x in q3.values())/1e8:>8.0f}亿 "
              f"v2={sum(x['value'] for x in q2.values())/1e8:>8.0f}亿")

    agg = defaultdict(lambda: defaultdict(float))
    for e in events:
        l1 = ind.get(e["code"], "未分类")
        px = close.get(e["code"], 0.0)
        if e["classification"] in ("increase", "decrease"):
            agg[l1]["social_active_yi"] += fnum(e["delta_shares"]) * px / 1e8
        elif e["classification"] == "new_visible":
            q = con.execute("select hold_market_cap from holder_raw where report_date='2026-09-30' and code=? and holder_code=?",
                            (e["code"], e["holder_code"])).fetchone()
            agg[l1]["social_new_yi"] += (fnum(q[0]) if q else 0.0) / 1e8
        elif e["classification"] == "exit":
            agg[l1]["social_exit_yi"] += fnum(e["prev_shares"]) * px / 1e8

    for name in ("fund", "qfii", "insurance"):
        for code in set(peers[name]) | set(peers_q2[name]):
            l1 = ind.get(code)
            if not l1:
                continue
            q3s = peers[name].get(code, {}).get("shares", 0.0)
            q2s = peers_q2[name].get(code, {}).get("shares", 0.0)
            agg[l1][f"{name}_delta_yi"] += (q3s - q2s) * close.get(code, 0.0) / 1e8
            agg[l1][f"{name}_q3_value_yi"] += peers[name].get(code, {}).get("value", 0.0) / 1e8

    rows = []
    for l1, x in agg.items():
        # 基金覆盖不完整，只展示，不并入 peer_delta
        peer_delta = x["qfii_delta_yi"] + x["insurance_delta_yi"]
        social = x["social_active_yi"]
        lower = social - x["social_exit_yi"]
        upper = social + x["social_new_yi"]
        b = bounds.get(l1)
        if b:
            lower = float(b["net_lower_yi"])
            upper = float(b["net_upper_yi"])
        identified = lower > 0 or upper < 0
        social_sign = 1 if lower > 0 else -1 if upper < 0 else 0
        peer_sign = 1 if peer_delta > 1.0 else -1 if peer_delta < -1.0 else 0
        if not identified:
            flag = "range_crosses_zero"
        elif peer_sign == 0:
            flag = "no_peer_signal"
        elif social_sign == peer_sign:
            flag = "consensus"
        else:
            flag = "divergent"
        rows.append({
            "industry_l1": l1,
            "social_active_yi": round(social, 2),
            "social_new_yi": round(x["social_new_yi"], 2),
            "social_exit_yi": round(x["social_exit_yi"], 2),
            "social_lower_yi": round(lower, 2),
            "social_upper_yi": round(upper, 2),
            "social_identified": identified,
            "qfii_delta_yi": round(x["qfii_delta_yi"], 2),
            "insurance_delta_yi": round(x["insurance_delta_yi"], 2),
            "peer_delta_yi": round(peer_delta, 2),
            "fund_delta_yi_DO_NOT_USE": round(x["fund_delta_yi"], 2),
            "flag": flag,
        })
    rows.sort(key=lambda r: -abs(r["social_active_yi"]))

    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    with out.open("w", newline="", encoding="utf-8-sig") as f:
        w = csv.DictWriter(f, fieldnames=list(rows[0].keys()))
        w.writeheader()
        w.writerows(rows)
    print("wrote", out)
    print(f"{'industry':<10} {'social':>8} {'lower':>8} {'upper':>8} {'qfii':>7} {'ins':>7} {'peer':>8}  flag")
    for r in rows[:20]:
        print(f"{r['industry_l1']:<10} {r['social_active_yi']:>8.1f} {r['social_lower_yi']:>8.1f} "
              f"{r['social_upper_yi']:>8.1f} {r['qfii_delta_yi']:>7.1f} {r['insurance_delta_yi']:>7.1f} "
              f"{r['peer_delta_yi']:>8.1f}  {r['flag']}")
    con.close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
