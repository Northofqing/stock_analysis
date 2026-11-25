#!/usr/bin/env python3
"""6.10 用户可见推送文案审计（只读 data/push_log/<date>）。

按首行识别模板，检查参考语义与禁止词：
- 09:25 竞价：reference 时必须有「竞价参考价」，不得有「买价」，
  且必须保留「T+1 不可卖」；
- 候选触发（含 ticket 盘中 `⚡ 突破确认`）：不得有「低吸参考」，必须有
  「参考区间」与「非自动买入」；
- 价格失效（`⚠ 价格失效` / 候选失效）：不得出现买入语义；
- 持仓建议：必须有「非下单指令」；
- 定向监控：只检查不出现「保证成交/可执行」。
当前日期是切换前/后的基线，--expect reference 才把违规作为失败。
"""
from __future__ import annotations

import argparse
import datetime as dt
import json
import re
from collections import Counter
from pathlib import Path
from typing import Any


def classify(first_line: str) -> str:
    # 竞价热点量能的首行也含 09:25/竞价，必须先于 auction_0925 判。
    if "竞价热点量能" in first_line:
        return "auction_volume"
    if "09:25" in first_line and "竞价" in first_line:
        return "auction_0925"
    # ticket 盘中触发走 Hit::render()，首行是「⚡ 突破确认」；
    # legacy 候选模板首行是「候选触发」，两者都按候选触发口径审计。
    if "突破确认" in first_line or "候选触发" in first_line:
        return "candidate_triggered"
    if "价格失效" in first_line or "候选失效" in first_line:
        return "price_invalidated"
    if "持仓建议" in first_line or "持仓风险" in first_line:
        return "holding_plan"
    if "明日观察池" in first_line:
        return "tomorrow_watch"
    if "明日计划" in first_line:
        return "tomorrow_plan"
    if "竞价热点量能" in first_line:
        return "auction_volume"
    if "昨日关注回填" in first_line:
        return "watchlist_tracking"
    if "盘前热点" in first_line:
        return "p01"
    if "定向监控" in first_line:
        return "intraday_watch"
    return "other"


def _without_negated_buy(text: str) -> str:
    """「不建议买入」是负面提示，不能当成「建议买入」违规。"""
    return text.replace("不建议买入", "")


def _watchlist_stale_days(text: str) -> int | None:
    """R-13 标题里的 MM-DD → MM-DD；返回日历日跨度。

    只用于审计提示：正常 T+1 跨周末最多 3 天；超过 4 天说明
    A-10 断供后拿了更早的名单。
    """
    match = re.search(r"昨日关注回填（(\d{2})-(\d{2})\s*→\s*(\d{2})-(\d{2})）", text)
    if not match:
        return None
    try:
        start = dt.date(2026, int(match.group(1)), int(match.group(2)))
        end = dt.date(2026, int(match.group(3)), int(match.group(4)))
    except ValueError:
        return None
    return (end - start).days


def audit_text(text: str, kind: str, expect: str) -> list[str]:
    errors: list[str] = []
    body = _without_negated_buy(text)
    if kind == "auction_0925":
        if expect == "reference":
            if "竞价参考价" not in text:
                errors.append("缺少「竞价参考价」")
            if "买价" in text:
                errors.append("仍出现「买价」")
        if "T+1 不可卖" not in text:
            errors.append("缺少「T+1 不可卖」")
    elif kind == "candidate_triggered":
        if "低吸参考" in body:
            errors.append("仍出现「低吸参考」")
        if "参考区间" not in text:
            errors.append("缺少「参考区间」")
        if "非自动买入" not in text:
            errors.append("缺少「非自动买入」")
    elif kind == "price_invalidated":
        for word in ("买价", "低吸", "建议买入", "保证成交"):
            if word in body:
                errors.append(f"出现「{word}」")
    elif kind == "holding_plan":
        if "非下单指令" not in text:
            errors.append("缺少「非下单指令」")
        # 四态：参考价、触发/风险、止损。持仓建议与持仓风险是两种模板，
        # 分别用「成本参考价位/止损线」和「触发:/距止损」覆盖。
        has_plan = "成本参考价位" in text and "止损线" in text
        has_risk = "触发:" in text and "距止损" in text
        if not (has_plan or has_risk):
            errors.append("缺少参考价/止损或触发/距止损")
    elif kind == "tomorrow_watch":
        if expect == "reference":
            if "参考区间" not in text:
                errors.append("缺少「参考区间」")
            if "未核验成交" not in text:
                errors.append("缺少「未核验成交」")
            # R-07 四态：参考区间 / 触发 / 止损 / 无买入禁词。
            if "触发" not in text:
                errors.append("缺少「触发」")
            if "止损" not in text:
                errors.append("缺少「止损」")
        for word in ("低吸", "买价", "建议买入", "保证成交"):
            if word in body:
                errors.append(f"出现「{word}」")
    elif kind == "tomorrow_plan":
        if expect == "reference":
            if "参考区间" not in text:
                errors.append("缺少「参考区间」")
            if "非下单指令" not in text:
                errors.append("缺少「非下单指令」")
        for word in ("买点", "加仓价", "目标价", "买价", "建议买入", "保证成交"):
            if word in body:
                errors.append(f"出现「{word}」")
    elif kind == "auction_volume":
        if "非下单指令" not in text and "辅助建议" not in text:
            errors.append("缺少「非下单指令/辅助建议」")
        # 有观察池参考条目时，四态必须同时出现参考区间/触发/放弃。
        if "观察池参考区间" in text:
            if "触发" not in text:
                errors.append("缺少「触发」")
            if "放弃" not in text:
                errors.append("缺少「放弃」")
        for word in ("买价", "建议买入", "保证成交"):
            if word in body:
                errors.append(f"出现「{word}」")
    elif kind == "p01":
        if "样本观察" not in text:
            errors.append("缺少「样本观察」")
        # 有计划行时，四态必须齐全：区间/突破/放弃；没有计划行则不强制。
        if "计划:" in text:
            if "区间" not in text and "参考" not in text:
                errors.append("计划缺「区间/参考」")
            if "突破" not in text:
                errors.append("计划缺「突破」")
            if "放弃" not in text:
                errors.append("计划缺「放弃」")
        for word in ("建议买入", "保证成交", "买价"):
            if word in body:
                errors.append(f"出现「{word}」")
    elif kind == "watchlist_tracking":
        stale_days = _watchlist_stale_days(text)
        if stale_days is not None and stale_days > 4:
            errors.append(
                f"昨日关注回填跨度 {stale_days} 天，疑似 A-10 断供后拿陈旧名单"
            )
    elif kind == "p01":
        if "题材强度报告" in text and "非入场建议" not in text:
            errors.append("题材强度报告缺少「非入场建议」")
        # 已经明确不可成交/没有正式计划时，不得再出现数字竞价参考价。
        if ("不可成交" in text or "计划: 无" in text) and re.search(
            r"(竞价参考价|参考价|买价)\s*[:：]\s*[-+]?\d", text
        ):
            errors.append("不可成交/无计划仍展示数字参考价")
    elif kind == "intraday_watch":
        for word in ("保证成交", "可执行"):
            if word in text:
                errors.append(f"出现「{word}」")
    for word in ("保证成交", "保证买入"):
        if word in text:
            errors.append(f"出现「{word}」")
    return errors


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", required=True)
    parser.add_argument("--date", required=True)
    parser.add_argument("--expect", choices=("reference", "legacy", "any"), default="any")
    parser.add_argument("--json", action="store_true")
    parser.add_argument(
        "--strict-consistency",
        action="store_true",
        help="把跨流一致性错误也作为失败（默认仅 reference 模式失败）",
    )
    args = parser.parse_args()

    directory = Path(args.root) / "data" / "push_log" / args.date
    if not directory.is_dir():
        print(f"push_log 目录不存在: {directory}")
        return 2

    counts: Counter[str] = Counter()
    failures: list[dict[str, Any]] = []
    files = 0
    bodies: list[tuple[str, str]] = []
    for path in sorted(directory.glob("*.md")):
        bodies.append((path.name, path.read_text(encoding="utf-8", errors="replace")))
    # counted/durable 推送只写审计 JSON（P01/持仓/竞价量能常见），正文在
    # rendered_content；与 .md 一起审计，避免漏模板。
    for path in sorted(directory.glob("*.json")):
        try:
            payload = json.loads(path.read_text(encoding="utf8"))
        except (OSError, ValueError):
            continue
        text = payload.get("rendered_content") or ""
        if text:
            bodies.append((path.name, text))
    for name, text in bodies:
        files += 1
        first = text.splitlines()[0] if text.splitlines() else ""
        kind = classify(first)
        if kind == "other":
            # 持仓建议/持仓风险的首行是 banner（仓位/数据状态），
            # 模板名在第二行；按正文兜底识别，避免整类漏审。
            for marker, fallback in (
                ("🎯 持仓建议", "holding_plan"),
                ("🚨 持仓风险", "holding_plan"),
                ("竞价热点量能", "auction_volume"),
                ("盘前热点", "p01"),
                ("明日观察池", "tomorrow_watch"),
                ("明日计划", "tomorrow_plan"),
            ):
                if marker in text:
                    kind = fallback
                    break
        counts[kind] += 1
        errors = audit_text(text, kind, args.expect)
        if errors:
            failures.append(
                {"file": name, "kind": kind, "errors": errors, "head": first[:120]}
            )

    result = {
        "date": args.date,
        "files": files,
        "kinds": dict(counts),
        "expect": args.expect,
        "failures": failures,
    }
    if args.json:
        print(json.dumps(result, ensure_ascii=False, indent=2))
    else:
        print(f"{args.date} push_log={files} kinds={dict(counts)} expect={args.expect}")
        for item in failures[:20]:
            print(f"{item['file']} [{item['kind']}] " + "；".join(item["errors"]))
        if len(failures) > 20:
            print(f"... 其余 {len(failures)-20} 个")
    if (args.expect == "reference" or args.strict_consistency) and failures:
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
