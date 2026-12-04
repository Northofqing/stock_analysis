#!/usr/bin/env python3
"""审计实际推送正文是否越界：文档六类主推送只允许量价描述。

数据源是运行根的 data/push_log（不是源码推断）：
- *_audit_pending.json 里的 rendered_content 是实际投递正文；
- *.md 是没有 counted envelope 的原始推送正文；
- 只审计文档六类主推送；技术卡/新闻分析/DataMode 不在本脚本范围内。

退出码：0 全部通过；1 发现越界；2 读取/参数错误。
"""
from __future__ import annotations

import argparse
import json
import re
import sys
from dataclasses import dataclass
from datetime import date
from pathlib import Path
from typing import Iterable

DEFAULT_ROOT = Path("/Users/zhangzhen/.local/share/stock-analysis-runtime/data/push_log")

# counted durable kinds that belong to the documented main-push scope
MAIN_KINDS = {
    "PreopenNewsHot",  # 盘前热点
    "AuctionVolume",   # 09:25 竞价量能
    "HoldingPlan",     # 持仓摘要
    "TomorrowWatch",   # R-07 明日观察池
    "EntryTrigger",    # 盘中触发确认
    "AnomalyAlert",    # 盘中异动告警
}

# raw markdown 没有 durable kind，用正文标题识别；不能识别的不算主推送
RAW_MARKERS = (
    ("竞价参考价", "AuctionReference"),
    ("明日观察池", "TomorrowWatch"),
    ("突破确认", "EntryTrigger"),
    ("定向监控", "AnomalyAlert"),
)

# 只匹配“数值型/技术指标”字段；普通“量比”与“量价”是文档允许的
FORBIDDEN = (
    ("MACD", re.compile(r"\bMACD\b", re.I)),
    ("KDJ", re.compile(r"\bKDJ\b", re.I)),
    ("SKDJ", re.compile(r"\bSKDJ\b", re.I)),
    ("RSI", re.compile(r"\bRSI\b", re.I)),
    ("MA5", re.compile(r"\bMA5\b|\bma5\b")),
    ("MA10", re.compile(r"\bMA10\b|\bma10\b")),
    ("MA20", re.compile(r"\bMA20\b|\bma20\b")),
    ("ATR14", re.compile(r"\bATR14\b|\batr14\b", re.I)),
    ("5日量比", re.compile(r"5日量比")),
    ("技术参考", re.compile(r"技术参考")),
)

# 非数值、但严格按“只展示量价描述”属于边界文案；单独告警，不判失败
SOFT_WARNINGS = (
    ("ma 回踩", re.compile(r"\bma\s*回踩", re.I)),
)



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


def find_flags(text: str) -> list[tuple[str, str]]:
    hits: list[tuple[str, str]] = []
    for name, pattern in FORBIDDEN:
        if pattern.search(text):
            for line in text.splitlines():
                if pattern.search(line):
                    hits.append((name, line.strip()))
                    break
    return hits


def find_soft_warnings(text: str) -> list[tuple[str, str]]:
    hits: list[tuple[str, str]] = []
    for name, pattern in SOFT_WARNINGS:
        if pattern.search(text):
            for line in text.splitlines():
                if pattern.search(line):
                    hits.append((name, line.strip()))
                    break
    return hits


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
    args = parser.parse_args(argv)

    try:
        records = list(iter_records(args.root, args.date))
    except Exception as exc:
        print(f"ERROR {exc}", file=sys.stderr)
        return 2

    main_records = [r for r in records if r.main]
    violations = []
    warnings = []
    for record in main_records:
        for name, line in find_flags(record.text):
            violations.append(
                {
                    "kind": record.kind,
                    "observed_at": record.observed_at,
                    "indicator": name,
                    "line": line,
                    "source": str(record.source),
                }
            )
        for name, line in find_soft_warnings(record.text):
            warnings.append(
                {
                    "kind": record.kind,
                    "observed_at": record.observed_at,
                    "indicator": name,
                    "line": line,
                    "source": str(record.source),
                }
            )

    if args.json:
        print(
            json.dumps(
                {
                    "date": args.date,
                    "records": len(records),
                    "main_records": len(main_records),
                    "violations": violations,
                    "warnings": warnings,
                },
                ensure_ascii=False,
                indent=2,
            )
        )
    else:
        print(f"date={args.date} records={len(records)} main={len(main_records)}")
        for record in main_records:
            flags = find_flags(record.text)
            soft = find_soft_warnings(record.text)
            if flags:
                status = "FLAG " + ",".join(n for n, _ in flags)
            elif soft:
                status = "WARN " + ",".join(n for n, _ in soft)
            else:
                status = "OK"
            print(f"{status:16} kind={record.kind:20} at={record.observed_at}")
            for _, line in flags:
                print(f"  {line}")
            for _, line in soft:
                print(f"  (边界) {line}")

    if violations and args.fail_on_violation:
        return 1
    if warnings and args.fail_on_warning:
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
