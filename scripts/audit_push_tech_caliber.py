#!/usr/bin/env python3
"""审计实际推送正文是否越界：文档六类主推送只允许量价描述。

数据源是运行根的 data/push_log（不是源码推断）：
- *_audit_pending.json 里的 rendered_content 是实际投递正文；
- *.md 是没有 counted envelope 的原始推送正文；
- 只审计文档六类主推送；技术卡/新闻分析/DataMode 不在本脚本范围内。

默认只报告。严格检查未通过时退出 1，读取或参数错误时退出 2。
"""
from __future__ import annotations

import argparse
import json
import re
import sys
from dataclasses import dataclass
from datetime import date, timedelta
from pathlib import Path
from typing import Iterable

if __package__:
    from .reliability_common import Calendar
else:
    from reliability_common import Calendar

DEFAULT_ROOT = Path("/Users/zhangzhen/.local/share/stock-analysis-runtime/data/push_log")

# counted durable kinds that belong to the documented main-push scope
MAIN_KINDS = {
    "PreopenNewsHot",  # 盘前热点
    "AuctionReference",  # 09:25 竞价参考价
    "AuctionVolume",   # 09:25 竞价量能
    "HoldingPlan",     # 持仓摘要
    "TomorrowWatch",   # R-07 明日观察池
    "EntryTrigger",    # 盘中触发确认
    "AnomalyAlert",    # 盘中异动告警
}

# raw markdown 没有 durable kind，用正文标题识别；不能识别的不算主推送
RAW_MARKERS = (
    ("竞价参考价", "AuctionReference"),
    ("09:25 竞价买价", "AuctionReference"),
    ("09:25 趋势复核", "AuctionReference"),
    ("明日观察池", "TomorrowWatch"),
    ("突破确认", "EntryTrigger"),
    ("⚠ 价格失效", "EntryTrigger"),
    ("定向监控", "AnomalyAlert"),
)

# 只匹配“数值型/技术指标”字段；普通“量比”与“量价”是文档允许的
# 中文也属于 Unicode 单词字符，\b 会漏掉“站上MA20均线”。仅排除相邻的 ASCII 标识符。
FORBIDDEN = (
    ("MACD", re.compile(r"\bMACD\b", re.I | re.ASCII)),
    ("KDJ", re.compile(r"\bKDJ\b", re.I | re.ASCII)),
    ("SKDJ", re.compile(r"\bSKDJ\b", re.I | re.ASCII)),
    ("RSI", re.compile(r"\bRSI(?:6|12|24)?\b", re.I | re.ASCII)),
    ("MA5", re.compile(r"\bMA[ \t]*5\b", re.I | re.ASCII)),
    ("MA10", re.compile(r"\bMA[ \t]*10\b", re.I | re.ASCII)),
    ("MA20", re.compile(r"\bMA[ \t]*20\b", re.I | re.ASCII)),
    ("ATR14", re.compile(r"\bATR[ \t]*14\b", re.I | re.ASCII)),
    ("5日量比", re.compile(r"(?<!\d)5[ \t]*日量比")),
    ("技术参考", re.compile(r"技术参考")),
)

SOFT_WARNINGS = (
    ("ma 回踩", re.compile(r"\bma[ \t]*回踩", re.I | re.ASCII)),
    ("量价重复", re.compile(r"量价[ \t]*量价")),
)


# 只检查模板中的量价字段，避开来源新闻、提案中的日期和价格。
DAILY_FIELD = re.compile(r"^(?:(?:日线|指标)[:：]\s*|上一交易日)?量价\s+([^｜]+)")
DAILY_DATE = re.compile(r"（(\d{4}-\d{2}-\d{2}) 未复权）\s*$")
TRIGGER_PRICE = re.compile(r"触发位[ \t]+(\d+\.\d{2})(?!\d)")


@dataclass(frozen=True)
class Record:
    kind: str
    observed_at: str
    text: str
    source: Path
    main: bool


def classify_raw(text: str) -> tuple[str, bool]:
    for marker, kind in RAW_MARKERS:
        if marker in text:
            return kind, True
    return "raw_markdown", False


def record_from_json(path: Path) -> Record:
    data = json.loads(path.read_text())
    kind = str(data.get("durable_push_kind") or "?")
    return Record(
        kind=kind,
        observed_at=str(data.get("observed_at") or ""),
        text=str(data.get("rendered_content") or ""),
        source=path,
        main=kind in MAIN_KINDS,
    )


def record_from_md(path: Path) -> Record:
    text = path.read_text()
    kind, main = classify_raw(text)
    return Record(
        kind=kind,
        observed_at=path.name[:6],
        text=text,
        source=path,
        main=main,
    )


def iter_records(root: Path, day: str) -> Iterable[Record]:
    directory = root / day
    if not directory.is_dir():
        raise FileNotFoundError(f"push log day not found: {directory}")
    for path in sorted(directory.glob("*_audit_pending.json")):
        yield record_from_json(path)
    for path in sorted(directory.glob("*.md")):
        yield record_from_md(path)


def first_hits(text: str, rules: tuple[tuple[str, re.Pattern[str]], ...]) -> list[tuple[str, str]]:
    lines = text.splitlines()
    hits = []
    for name, pattern in rules:
        for line in lines:
            if pattern.search(line):
                hits.append((name, line.strip()))
                break
    return hits


def find_flags(text: str) -> list[tuple[str, str]]:
    hits = first_hits(text, FORBIDDEN)
    for line in text.splitlines():
        if len(set(TRIGGER_PRICE.findall(line))) > 1:
            hits.append(("触发位冲突", line.strip()))
    return hits


def find_soft_warnings(text: str) -> list[tuple[str, str]]:
    return first_hits(text, SOFT_WARNINGS)


def check_daily(text: str, cutoff: date, calendar: Calendar):
    count = 0
    flags, warnings = [], []
    for line in text.splitlines():
        field = DAILY_FIELD.match(line.strip())
        if not field:
            continue
        count += 1
        stamp = DAILY_DATE.search(field[1])
        if not stamp:
            flags.append(("日线日期或复权口径缺失", line.strip()))
            continue
        try:
            observed = date.fromisoformat(stamp[1])
            trading = calendar.trading(observed)
        except ValueError:
            trading = False
        if not trading or observed > cutoff:
            flags.append(("日线日期无效或越界", line.strip()))
        elif observed < cutoff:
            warnings.append(("日线滞后", line.strip()))
    return count, flags, warnings


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=DEFAULT_ROOT)
    parser.add_argument("--date", default=date.today().isoformat())
    parser.add_argument("--json", action="store_true", help="输出机器可读结果")
    parser.add_argument(
        "--fail-on-violation",
        action="store_true",
        help="发现主推送越界时返回 exit 1",
    )
    parser.add_argument(
        "--fail-on-warning",
        action="store_true",
        help="发现边界文案告警时也返回 exit 1",
    )
    parser.add_argument(
        "--check-daily",
        action="store_true",
        help="按日志业务日核对日线日期与未复权标记。零量价样本或越界返回 1，旧日线单独告警",
    )
    args = parser.parse_args(argv)

    try:
        if args.check_daily:
            day = date.fromisoformat(args.date)
            calendar = Calendar(Path(__file__).resolve().parents[1] / "config/a_share_market_holidays.csv")
            prev = day - timedelta(days=1)
            while not calendar.trading(prev):
                prev -= timedelta(days=1)
            evening = day if calendar.trading(day) else prev
        records = list(iter_records(args.root, args.date))
    except Exception as exc:
        print(f"ERROR {exc}", file=sys.stderr)
        return 2

    main_records = [r for r in records if r.main]
    violations, warnings = [], []
    daily_lines = 0
    if not args.json:
        print(f"date={args.date} records={len(records)} main={len(main_records)}")
    for record in main_records:
        flags = find_flags(record.text)
        soft = find_soft_warnings(record.text)
        if args.check_daily:
            cutoff = evening if record.kind == "TomorrowWatch" else prev
            n, errors, stale = check_daily(record.text, cutoff, calendar)
            daily_lines += n
            flags.extend(errors)
            soft.extend(stale)
        for items, target in ((flags, violations), (soft, warnings)):
            for name, line in items:
                target.append({
                    "kind": record.kind,
                    "observed_at": record.observed_at,
                    "indicator": name,
                    "line": line,
                    "source": str(record.source),
                })
        if not args.json:
            status = "FLAG" if flags else "WARN" if soft else "OK"
            print(f"{status:16} kind={record.kind:20} at={record.observed_at}")
            for name, line in flags + soft:
                print(f"  [{name}] {line}")

    if args.json:
        result = dict(date=args.date, records=len(records), main_records=len(main_records),
                      violations=violations, warnings=warnings)
        if args.check_daily:
            result["daily_lines"] = daily_lines
        print(json.dumps(result, ensure_ascii=False, indent=2))
    elif args.check_daily:
        print(f"daily_lines={daily_lines}")

    if args.check_daily and not daily_lines:
        return 1
    if violations and (args.fail_on_violation or args.check_daily):
        return 1
    if warnings and args.fail_on_warning:
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
