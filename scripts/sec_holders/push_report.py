#!/usr/bin/env python3
"""社保/养老金季度持仓与买卖点飞书推送（research-only）。

默认 dry-run；--send 才调用 magiclaw。
数据：--source institutional 读 op 68 PIT；默认 top10 为研究回放。

用法：
  python3 scripts/sec_holders/push_report.py --date 2026-09-30
  python3 scripts/sec_holders/push_report.py --date 2026-09-30 --send
"""
from __future__ import annotations

import argparse
import json
import os
import sqlite3
import statistics
import subprocess
from collections import defaultdict
from datetime import date as Date
from pathlib import Path

PANEL = "data/sec_holders/sec_holders_panel.sqlite"
MAIN_DB = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"
RAW = Path("data/sec_holders/raw/top10")
ROUNDTRIPS = "data/sec_holders/account_roundtrips.csv"
NEWS_PENSION = Path("data/sec_holders/news_pension_2026Q3.csv")
TYPES = ("社保", "基本养老", "养老金产品")


def fnum(x):
    try:
        return float(x)
    except (TypeError, ValueError):
        return 0.0


def prev_quarter(d):
    y, m, _ = (int(x) for x in d.split("-"))
    q = (m - 1) // 3 + 1
    if q == 1:
        return f"{y-1}-12-31"
    if q == 2:
        return f"{y}-03-31"
    if q == 3:
        return f"{y}-06-30"
    return f"{y}-09-30"


def fmt_yi(x):
    return f"{x/1e8:.1f}亿" if x >= 1e8 else f"{x/1e4:.0f}万"


def load_update_dates(date):
    out = {}
    for p in sorted((RAW / date).glob("*.json")):
        try:
            d = json.loads(p.read_text())
        except Exception:
            continue
        ups = [str(r.get("UPDATE_DATE"))[:10] for r in (d.get("result") or {}).get("data") or []
               if r.get("UPDATE_DATE")]
        if ups:
            out[p.stem] = max(ups)
    return out


class Px:
    def __init__(self):
        self.con = sqlite3.connect(f"file:{MAIN_DB}?mode=ro", uri=True)
        self.trading = [r[0] for r in self.con.execute(
            "select distinct date from stock_daily order by date")]
        self.idx = {d: i for i, d in enumerate(self.trading)}
        self.cache = {}
        self.close_cache = {}
        self.latest = self.trading[-1]

    def prefetch_closes(self, codes, date):
        """Fast path: report dates are trading days; exact-date rows cover almost all codes."""
        codes = sorted({c for c in codes if c})
        for i in range(0, len(codes), 500):
            chunk = codes[i:i + 500]
            ph = ",".join("?" for _ in chunk)
            rows = self.con.execute(
                f"select code,close from stock_daily where date=? and close is not null and code in ({ph})",
                (date, *chunk))
            for code, close in rows:
                self.close_cache[(code, date)] = float(close)

    def prefetch_pct(self, codes, start):
        """One query for the return series needed by ret(code, entry, latest)."""
        codes = sorted({c for c in codes if c})
        for i in range(0, len(codes), 500):
            chunk = codes[i:i + 500]
            ph = ",".join("?" for _ in chunk)
            rows = self.con.execute(
                f"select code,date,pct_chg from stock_daily "
                f"where code in ({ph}) and date>=? and pct_chg is not null",
                (*chunk, start))
            for code, d, pct in rows:
                self.cache.setdefault(code, {})[d] = float(pct)

    def s(self, code):
        if code not in self.cache:
            self.cache[code] = {d: float(p) for d, p in self.con.execute(
                "select date,pct_chg from stock_daily where code=? and pct_chg is not null", (code,))}
        return self.cache[code]

    def close(self, code, date):
        key = (code, date)
        if key in self.close_cache:
            return self.close_cache[key]
        row = self.con.execute(
            "select close from stock_daily where code=? and date<=? and close is not null order by date desc limit 1",
            (code, date)).fetchone()
        value = float(row[0]) if row else None
        self.close_cache[key] = value
        return value

    def ret(self, code, start, end):
        s = self.s(code)
        i, j = self.idx.get(start), self.idx.get(end)
        if i is None or j is None or j <= i:
            return None
        r = 1.0
        n = 0
        for d in self.trading[i:j + 1]:
            if d in s:
                r *= 1 + s[d] / 100
                n += 1
        return r - 1 if n else None

    def next_trading(self, d):
        for x in self.trading:
            if x > d:
                return x
        return None


def latest_actions(con, date, px, source="top10"):
    prev = prev_quarter(date)
    social_codes = {r[0] for r in con.execute(
        "select code from stock_period where report_date=?", (date,))}
    prev_social_codes = {r[0] for r in con.execute(
        "select code from stock_period where report_date=?", (prev,))} if prev else set()
    social_universe = social_codes | prev_social_codes
    cur = defaultdict(float); pre = defaultdict(float)
    names = {}; holders_cur = defaultdict(set); holders_pre = defaultdict(set)
    if source == "institutional":
        rows = list(con.execute(
            "select report_date,code,name,holder_name,shares,holder_type from institutional_holdings "
            "where report_date in (?,?)", (prev, date))) if prev else list(con.execute(
            "select report_date,code,name,holder_name,shares,holder_type from institutional_holdings "
            "where report_date=?", (date,)))
        for rd, code, name, holder, shares, typ in rows:
            typ = {"social": "社保", "basic_pension": "基本养老",
                   "pension_product": "养老金产品"}.get(typ)
            if typ not in TYPES:
                continue
            key = (code, typ)
            names[code] = name
            if rd == date:
                cur[key] += fnum(shares); holders_cur[key].add(holder)
            else:
                pre[key] += fnum(shares); holders_pre[key].add(holder)
    else:
        rows = list(con.execute(
            "select report_date,code,name,holder_name,shares from top10_event where report_date in (?,?)",
            (prev, date))) if prev else list(con.execute(
            "select report_date,code,name,holder_name,shares from top10_event where report_date=?", (date,)))
        for rd, code, name, holder, shares in rows:
            typ = "基本养老" if "基本养老" in holder else ("养老金产品" if "养老金产品" in holder else "社保")
            if typ == "社保" and code not in social_universe:
                continue
            key = (code, typ)
            names[code] = name
            if rd == date:
                cur[key] += fnum(shares); holders_cur[key].add(holder)
            else:
                pre[key] += fnum(shares); holders_pre[key].add(holder)
    actions = defaultdict(list)
    for key in set(cur) | set(pre):
        code, typ = key
        c, p = cur.get(key, 0.0), pre.get(key, 0.0)
        if p == 0 and c > 0:
            act, delta = "new", c
        elif c == 0 and p > 0:
            act, delta = "exit", -p
        elif c > p:
            act, delta = "increase", c - p
        elif c < p:
            act, delta = "decrease", c - p
        else:
            continue
        close = px.close(code, date) or 0.0
        actions[typ].append({
            "code": code, "name": names.get(code) or code, "action": act,
            "delta": delta, "amount": abs(delta) * close,
            "holders": sorted((holders_cur if act in ("new", "increase") else holders_pre).get(key, [])),
        })
    return actions


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--date", default="2026-09-30")
    ap.add_argument("--source", default="top10", choices=("top10", "institutional"))
    ap.add_argument("--send", action="store_true")
    args = ap.parse_args()
    con = sqlite3.connect(PANEL)
    con.row_factory = sqlite3.Row
    px = Px()
    date = args.date
    meta = con.execute("select v from meta where k='dates'").fetchone()[0].split(",")
    if date not in meta:
        raise SystemExit(f"date {date} not in panel: {meta[-5:]}")
    prev = prev_quarter(date)
    if args.source == "institutional":
        prev_n = con.execute(
            "select count(*) from institutional_holdings where report_date=?", (prev,)).fetchone()[0]
        if prev_n == 0:
            raise SystemExit(f"prev_not_published: {prev}")
    prefetch_codes = set()
    for table in ("stock_period", "top10_event", "institutional_holdings"):
        prefetch_codes.update(r[0] for r in con.execute(
            f"select distinct code from {table} where report_date in (?,?)", (prev, date)))
    px.prefetch_closes(prefetch_codes, date)
    actions = latest_actions(con, date, px, args.source)
    ind = {r["code"]: r["industry_l1"] or "未分类" for r in con.execute("select code,industry_l1 from industry_map")}
    news_names, news_ind = {}, {}
    if NEWS_PENSION.exists():
        import csv as _csv
        with NEWS_PENSION.open(encoding="utf-8-sig") as f:
            for row in _csv.DictReader(f):
                code = (row.get("代码") or "").strip()
                if code:
                    news_names[code] = (row.get("简称") or "").strip()
                    news_ind[code] = (row.get("行业") or "").strip()
    for typ in TYPES:
        for a in actions[typ]:
            a["name"] = news_names.get(a["code"]) or a["name"]
    def ind_name(code):
        return ind.get(code) or news_ind.get(code) or "未分类"

    # holdings
    if args.source == "institutional":
        social_rows = list(con.execute(
            "select code,sum(shares) s from institutional_holdings where report_date=? and "
            "holder_type='social' group by code", (date,)))
        social_codes = {r["code"] for r in social_rows}
        social_n = len(social_codes)
        social_val = sum(fnum(r["s"]) * (px.close(r["code"], date) or 0) for r in social_rows)
    else:
        social_n, social_val = con.execute(
            "select count(*),coalesce(sum(hold_value),0) from stock_period where report_date=?", (date,)).fetchone()
        social_codes = {r[0] for r in con.execute(
            "select code from stock_period where report_date=?", (date,))}
    pension_codes = set()
    pension_val = 0.0
    # use latest holdings directly
    if args.source == "institutional":
        pension_rows = list(con.execute(
            "select code,sum(shares) s from institutional_holdings where report_date=? and "
            "holder_type in ('basic_pension','pension_product') group by code", (date,)))
    else:
        pension_rows = list(con.execute(
            "select code,sum(shares) s from top10_event where report_date=? and "
            "(holder_name like '%基本养老%' or holder_name like '%养老金产品%') group by code", (date,)))
    for r in pension_rows:
        pension_codes.add(r["code"])
        c = px.close(r["code"], date) or 0
        pension_val += fnum(r["s"]) * c

    # returns for latest buys, equal-weight by code
    if args.source == "institutional":
        upd = {r["code"]: r["d"] for r in con.execute(
            "select code,max(notice_date) d from institutional_holdings where report_date=? group by code", (date,))}
    else:
        upd = load_update_dates(date)
    buy_codes = {}
    for typ in TYPES:
        for a in actions[typ]:
            if a["action"] in ("new", "increase"):
                buy_codes[a["code"]] = typ
    entries = {}
    for code, typ in buy_codes.items():
        ev = upd.get(code)
        if not ev:
            continue
        entry = px.next_trading(ev)
        if entry:
            entries[code] = (entry, typ)
    if entries:
        px.prefetch_pct(entries.keys(), min(e for e, _ in entries.values()))
    rets = []
    for code, (entry, typ) in entries.items():
        r = px.ret(code, entry, px.latest)
        if r is not None:
            rets.append((r, px.ret("000905", entry, px.latest), typ))
    def stat(xs):
        if not xs:
            return "n=0"
        vals = [x[0] - (x[1] or 0) - 0.0021 for x in xs]
        return (f"n={len(xs)} 平均{statistics.mean(vals):+.1%} 中位{statistics.median(vals):+.1%} "
                f"胜率{sum(1 for v in vals if v>0)/len(vals):.0%}")

    # realized latest sells
    import csv
    rt = list(csv.DictReader(open(ROUNDTRIPS, encoding="utf-8-sig"))) if Path(ROUNDTRIPS).exists() else []
    sold = [r for r in rt if r.get("exit_report") == date and r.get("excess500") not in ("", "None")]
    sold_stat = "n=0"
    if sold:
        ex = [float(r["excess500"]) for r in sold]
        sold_stat = f"n={len(sold)} 平均{statistics.mean(ex):+.1%} 中位{statistics.median(ex):+.1%}"

    # 5y baseline
    all_ex = [float(r["excess500"]) for r in rt if r.get("excess500") not in ("", "None")]
    base = (f"n={len(all_ex)} 平均{statistics.mean(all_ex):+.1%} 中位{statistics.median(all_ex):+.1%}"
            if all_ex else "n=0")

    pension_cov_codes = pension_codes & social_codes
    pension_cov_val = 0.0
    for r in pension_rows:
        if r["code"] in pension_cov_codes:
            c = px.close(r["code"], date) or 0
            pension_cov_val += fnum(r["s"]) * c

    lines = []
    q = (int(date[5:7]) - 1) // 3 + 1
    lines.append(f"【社保/养老金 {date[:4]}Q{q} 持仓与买卖点】")
    lines.append("口径：ExternalV1 op68 InstitutionalHoldings（上游 Eastmoney），Tier B，未巨潮 PDF 核对；公积金无 A 股持仓。")
    lines.append("")
    lines.append("一、持仓")
    lines.append(f"社保：{social_n} 只，{social_val/1e8:.1f} 亿（组合重仓，不含理事会银行底仓）")
    if args.source == "institutional":
        lines.append(f"养老金（op 覆盖，含基本养老+产品）：{len(pension_codes)} 只/{pension_val/1e8:.1f} 亿")
    else:
        lines.append(f"养老金：新闻 154 只/360.61 亿；我们覆盖（社保池交集）{len(pension_cov_codes)} 只/{pension_cov_val/1e8:.1f} 亿，口径不同")
    lines.append("")
    lines.append("二、买入（股票级）")
    xs = actions["社保"]
    lines.append(f"社保：新进 {sum(1 for a in xs if a['action']=='new')}、增持 {sum(1 for a in xs if a['action']=='increase')}")
    if args.source == "institutional":
        pxs = actions["基本养老"] + actions["养老金产品"]
        lines.append(f"养老金：新进 {sum(1 for a in pxs if a['action']=='new')}、增持 {sum(1 for a in pxs if a['action']=='increase')}（op 覆盖）")
    else:
        lines.append("养老金：新闻口径 新进 57、增持 36（覆盖内 Top 如下）")
    for label, typs in (("社保", ("社保",)), ("养老金", ("基本养老", "养老金产品"))):
        buys = [a for typ in typs for a in actions[typ] if a["action"] in ("new", "increase")]
        buys.sort(key=lambda a: -a["amount"])
        for a in buys[:3]:
            h = "、".join(x.replace("全国社保基金", "").replace("组合", "") for x in a["holders"][:2])
            lines.append(f"  [{label}] {a['code']} {a['name']} {fmt_yi(a['amount'])} {ind_name(a['code'])} {h}")
    lines.append("")
    lines.append("三、卖出（股票级）")
    xs = actions["社保"]
    lines.append(f"社保：减持 {sum(1 for a in xs if a['action']=='decrease')}、退出 {sum(1 for a in xs if a['action']=='exit')}")
    if args.source == "institutional":
        pxs = actions["基本养老"] + actions["养老金产品"]
        lines.append(f"养老金：减持 {sum(1 for a in pxs if a['action']=='decrease')}、退出 {sum(1 for a in pxs if a['action']=='exit')}（op 覆盖）")
    else:
        lines.append("养老金：新闻口径 减持 25（覆盖内 Top 如下）")
    for label, typs in (("社保", ("社保",)), ("养老金", ("基本养老", "养老金产品"))):
        sells = [a for typ in typs for a in actions[typ] if a["action"] in ("decrease", "exit")]
        sells.sort(key=lambda a: -a["amount"])
        seen = set()
        for a in sells:
            if a["code"] in seen:
                continue
            seen.add(a["code"])
            h = "、".join(x.replace("全国社保基金", "").replace("组合", "") for x in a["holders"][:2])
            lines.append(f"  [{label}] {a['code']} {a['name']} {fmt_yi(a['amount'])} {ind_name(a['code'])} {h}")
            if len(seen) >= 3:
                break
    lines.append("")
    lines.append("四、收益")
    lines.append(f"本期新买（截至 {px.latest}，扣0.21%，等权）：{stat(rets)}")
    lines.append(f"本期已了结卖出（可见往返）：{sold_stat}")
    lines.append(f"五年跟披露基线：{base}（对中证500；No-Go）")
    lines.append("")
    lines.append("五、结论")
    lines.append("long-only 跟买不成立；仅 5 日 buy_id/sell_id 多空价差候选，需融券。")
    text = "\n".join(lines)
    out = Path(f"data/sec_holders/push_{date}.txt")
    out.write_text(text, encoding="utf-8")
    print(text)
    print(f"\n[chars] {len(text)}")
    print(f"[saved] {out}")

    if args.send:
        bin_path = os.environ.get("MAGICLAW_BIN") or "magiclaw"
        to = None
        for k in ("FEISHU_TO", "MAGICLAW_FEISHU_TO", "FEISHU_CHAT_ID", "FEISHU_OPEN_ID", "FEISHU_USER_ID", "FEISHU_EMAIL"):
            if os.environ.get(k):
                to = os.environ[k]; break
        if not to:
            raise SystemExit("missing FEISHU_TO/MAGICLAW_FEISHU_TO")
        cmd = [bin_path, "send", "--channel", "feishu", "--message", text, "--to", to]
        p = subprocess.run(cmd, cwd=os.environ.get("MAGICLAW_HOME") or None,
                           capture_output=True, text=True, timeout=30)
        print(f"[send] exit={p.returncode} stdout={p.stdout.strip()[:200]} stderr={p.stderr.strip()[:200]}")
        if p.returncode != 0:
            raise SystemExit(p.returncode)


if __name__ == "__main__":
    main()
