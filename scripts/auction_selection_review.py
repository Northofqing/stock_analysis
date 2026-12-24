"""只读复核 monitor 冻结的竞价名单，统计开盘至 D+1/D+5 收盘的毛涨跌。"""
import argparse
import datetime as dt
import json
import math
import sqlite3
from collections import Counter
from contextlib import closing
from pathlib import Path
from statistics import mean

if __package__:
    from .reliability_common import Calendar, SHANGHAI, clock, date, read_path
else:
    from reliability_common import Calendar, SHANGHAI, clock, date, read_path

CALENDAR = Calendar(Path(__file__).resolve().parents[1] / "config/a_share_market_holidays.csv")
DATA = Path.home() / ".local/share/stock-analysis-runtime/data"
GROUPS = ("qualified", "below_threshold", "top2", "rest", "trend_pass", "weak",
          "trend_top2", "top2_weak")
DAY = dt.timedelta(days=1)


def evidence_time(value):
    if value.startswith("unix-ms:"):
        return dt.datetime.fromtimestamp(int(value[8:]) / 1000, SHANGHAI)
    if value.isdecimal():
        return dt.datetime.fromtimestamp(int(value), SHANGHAI)
    return clock(value)


def load_snapshot(path, day):
    snap = json.loads(read_path(path.parent.resolve() / path.name))
    rows = snap["rows"]
    codes = {r["code"] for r in rows}
    if (snap["version"] not in (1, 2) or snap["date"] != day.isoformat()
            or (snap["version"] == 1 and not snap["batch_id"])
            or len(codes) != len(rows) or snap["verified_empty"] != (not rows)
            or not snap["requested"] or len(set(snap["requested"])) != len(snap["requested"])
            or (rows and codes != set(snap["requested"]))):
        raise ValueError(f"{day} 批次日期、版本或覆盖不一致")
    if snap["version"] == 2:
        parts = snap["parts"]
        batches = {code: p["batch_id"] for p in parts for code in p["requested"]}
        start = dt.datetime.combine(day, dt.time(9, 25), SHANGHAI)
        end = start + dt.timedelta(minutes=5)
        arrivals = [clock(p["received_at"]) for p in parts]
        frozen = clock(snap["frozen_at"])
        if (not arrivals or arrivals != sorted(arrivals) or clock(snap["received_at"]) != arrivals[-1]
                or not start <= arrivals[0] <= arrivals[-1] <= frozen < end):
            raise ValueError(f"{day} 分片收齐或冻结时间异常")
        if (not snap["round_id"]
                or [code for p in parts for code in p["requested"]] != snap["requested"]
                or any(not p["batch_id"] or not 1 <= len(p["requested"]) <= 50
                       or p["verified_empty"] != snap["verified_empty"] for p in parts)
                or any(r["batch_id"] != batches[r["code"]] for r in rows)):
            raise ValueError(f"{day} 分片与原生批次不一致")
        by_code = {r["code"]: r for r in rows}
        for part, arrival in zip(parts, arrivals):
            for entry in [part] + [by_code[c] for c in part["requested"] if c in by_code]:
                if "observed_at" in entry:
                    seen = evidence_time(entry["observed_at"])
                    if not start <= seen <= min(arrival + dt.timedelta(seconds=1), frozen):
                        raise ValueError(f"{day} 观测时钟越界")
    ranked = [r for r in rows if r["rank"] is not None]
    if ([r["rank"] for r in ranked] != list(range(1, len(ranked) + 1))
            or any(not math.isfinite(r["ratio"]) or r["ratio"] < 5 for r in ranked)
            or sorted(ranked, key=lambda r: (-r["ratio"], r["code"])) != ranked
            or any((r["rank"] is not None) != (r["reason"] == "qualified") for r in rows)
            or [r["code"] for r in ranked[:2]] != snap["top2"]
            or [r["code"] for r in rows if r["selected"]] != snap["trend_top2"]
            or [r["code"] for r in ranked[:2] if r["trend"] == "pass"] != snap["trend_top2"]):
        raise ValueError(f"{day} 冻结排名与入选名单不一致")
    return snap


def horizon(day, n, as_of):
    while n:
        day += DAY
        if day > as_of:
            return None
        if CALENDAR.trading(day):
            n -= 1
    return day


def gross_change(db, code, day, end):
    pair = db.execute("""
        SELECT a.open, b.close FROM stock_daily a JOIN stock_daily b ON b.code=a.code
        WHERE a.code=? AND a.date=? AND b.date=?
          AND a.is_suspended=0 AND b.is_suspended=0 AND a.volume>0 AND b.volume>0
    """, (code, day.isoformat(), end.isoformat())).fetchone()
    if not pair or not all(isinstance(v, (int, float)) and math.isfinite(v) and v > 0 for v in pair):
        return None
    return 100 * (pair[1] / pair[0] - 1)


def review(db, root, start, end, as_of):
    if end < start:
        raise ValueError("结束日期早于起始日期")
    report = dict(start=str(start), end=str(end), last_close=str(as_of),
                  metric="未复权开盘至指定交易日收盘毛涨跌，非成交净胜率",
                  missing_days=[], verified_empty_days=[], watchlists={})
    reasons = Counter()
    groups = {n: {key: [] for key in GROUPS} for n in (1, 5)}
    pending = {n: Counter() for n in groups}
    paired = {n: {"qualified_vs_below_threshold": [], "top2_vs_rest": [], "trend_pass_vs_weak": [],
                  "trend_top2_vs_top2_weak": []} for n in groups}
    day = start
    while day <= end:
        current = day
        day += DAY
        if not CALENDAR.trading(current):
            continue
        path = root / f"{current}.json"
        if not path.exists():
            report["missing_days"].append(str(current))
            continue
        snap = load_snapshot(path, current)
        if snap["verified_empty"]:
            report["verified_empty_days"].append(str(current))
        report["watchlists"][str(current)] = {key: snap[key] for key in ("top2", "trend_top2")}
        reasons.update(r["reason"] for r in snap["rows"])
        comparisons = []
        for row in snap["rows"]:
            if row["reason"] == "below_threshold":
                comparisons.append((row["code"], ["below_threshold"]))
                continue
            if row["rank"] is None:
                continue
            reasons["trend_" + row["trend"]] += 1
            keys = ["qualified", "top2" if row["rank"] <= 2 else "rest"]
            if row["trend"] in ("pass", "weak"):
                keys.append("trend_pass" if row["trend"] == "pass" else "weak")
            if row["selected"]:
                keys.append("trend_top2")
            elif row["rank"] <= 2 and row["trend"] == "weak":
                keys.append("top2_weak")
            comparisons.append((row["code"], keys))
        for n, all_groups in groups.items():
            target = horizon(current, n, as_of)
            daily = {key: [] for key in GROUPS}
            for code, keys in comparisons:
                if target is None:
                    pending[n].update(keys)
                    continue
                change = gross_change(db, code, current, target)
                for key in keys:
                    daily[key].append(change)
                    all_groups[key].append(change)
            # 同日双方都有完整行情才做差，避免拿不同市场日期比较。
            for name, values in paired[n].items():
                left, right = (daily[k] for k in name.split("_vs_"))
                if left and right and None not in left and None not in right:
                    values.append(mean(left) - mean(right))
    report["reasons"] = dict(reasons)
    for n, all_groups in groups.items():
        stats = report[f"D+{n}"] = {}
        for key, raw in all_groups.items():
            values = [x for x in raw if x is not None]
            stats[key] = dict(evaluated=len(values), missing=raw.count(None), pending=pending[n][key],
                              up_pct=round(100 * sum(x > 0 for x in values) / len(values), 2) if values else None,
                              mean_pct=round(mean(values), 4) if values else None)
        for key, values in paired[n].items():
            stats["paired_" + key] = dict(
                days=len(values),
                mean_difference_pp=round(mean(values), 4) if values else None,
                without_best_day_pp=round(mean(sorted(values)[:-1]), 4) if len(values) > 1 else None,
            )
    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    now = dt.datetime.now(SHANGHAI)
    last_close = now.date() if now.hour >= 15 else now.date() - DAY
    parser.add_argument("--start", type=date, required=True)
    parser.add_argument("--end", type=date, default=now.date())
    parser.add_argument("--as-of", type=date, default=last_close, help="仅使用截至该日的收盘数据")
    parser.add_argument("--data", type=Path, default=DATA)
    args = parser.parse_args()
    if args.as_of > last_close or args.end > now.date():
        parser.error("不能使用未来日期或尚未完成的收盘")
    root = args.data.resolve()
    with closing(sqlite3.connect((root / "stock_analysis.db").as_uri() + "?mode=ro", uri=True)) as connection:
        connection.execute("PRAGMA query_only=ON")
        connection.execute("BEGIN")
        result = review(connection, root / "auction_selection", args.start, args.end, args.as_of)
    print(json.dumps(result, ensure_ascii=False, indent=2))
