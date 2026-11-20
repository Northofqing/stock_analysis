#!/usr/bin/env python3
"""6.6 第二财务来源对账（只读，不写库）。

输入：
  --root        运行根（默认 /Users/zhangzhen/.local/share/stock-analysis-runtime）
  --date       业务日，对应 <root>/data/fundamentals/<date>/<code>.json（第一源）
  --second-dir 第二源目录，每只票一个 <code>.json，字段：
               code, report_date, fiscal_period, currency,
               revenue, net_profit, total_assets, equity, source

输出：
  逐票 MATCH / DIVERGENT / MISSING_SECOND / MISSING_PRIMARY；退出码 1 表示存在
  任一非 MATCH（fail-closed，供 cron/验收使用）。
"""
from __future__ import annotations

import argparse
import json
import sys
import tempfile
from pathlib import Path

DEFAULT_ROOT = Path("/Users/zhangzhen/.local/share/stock-analysis-runtime")
THRESHOLD = 0.01  # 相对差 1%

REVENUE_KEYS = ("biztotinco", "bizinco")
NET_PROFIT_KEYS = ("parenetp", "netprofit")
TOTAL_ASSETS_KEYS = ("totasset",)
EQUITY_KEYS = ("righaggr", "totequity")


def _line_value(kind: dict, keys: tuple[str, ...]) -> float | None:
    lines = kind.get("lines") or []
    for key in keys:
        for line in lines:
            if line.get("key") == key and line.get("value") is not None:
                return float(line["value"])
    return None


def primary_metrics(path: Path) -> dict:
    payload = json.loads(path.read_text(encoding="utf8"))
    kinds = payload.get("kinds") or {}
    income = kinds.get("Income") or {}
    balance = kinds.get("Balance") or {}
    return {
        "code": str(payload.get("code") or path.stem),
        "report_date": income.get("announced_on") or balance.get("announced_on"),
        "fiscal_period": None,
        "currency": income.get("currency") or balance.get("currency"),
        "revenue": _line_value(income, REVENUE_KEYS),
        "net_profit": _line_value(income, NET_PROFIT_KEYS),
        "total_assets": _line_value(balance, TOTAL_ASSETS_KEYS),
        "equity": _line_value(balance, EQUITY_KEYS),
        "source": (income.get("evidence") or {}).get("provider") or "primary",
    }


def relative_diff(left: float | None, right: float | None) -> float | None:
    if left is None or right is None:
        return None
    if left == 0.0 and right == 0.0:
        return 0.0
    base = max(abs(left), abs(right))
    if base == 0.0:
        return 0.0
    return abs(left - right) / base


def compare(primary: dict, second: dict) -> dict:
    fields = {}
    for field in ("revenue", "net_profit", "total_assets", "equity"):
        diff = relative_diff(primary.get(field), second.get(field))
        fields[field] = {
            "primary": primary.get(field),
            "second": second.get(field),
            "relative_diff": diff,
        }
    comparable = [item for item in fields.values() if item["relative_diff"] is not None]
    divergent = [name for name, item in fields.items() if item["relative_diff"] is not None and item["relative_diff"] > THRESHOLD]
    missing = [name for name, item in fields.items() if item["relative_diff"] is None]
    if not comparable:
        status = "MISSING_VALUES"
    elif divergent:
        status = "DIVERGENT"
    elif primary.get("report_date") and second.get("report_date") and primary["report_date"] != second["report_date"]:
        status = "PERIOD_MISMATCH"
    else:
        status = "MATCH"
    return {"status": status, "fields": fields, "divergent": divergent, "missing": missing}


def load_second(second_dir: Path) -> dict[str, dict]:
    out: dict[str, dict] = {}
    if not second_dir.is_dir():
        return out
    for path in sorted(second_dir.glob("*.json")):
        payload = json.loads(path.read_text(encoding="utf8"))
        code = str(payload.get("code") or path.stem)
        out[code] = payload
    return out


def run(root: Path, date: str, second_dir: Path) -> tuple[int, dict]:
    first_dir = root / "data" / "fundamentals" / date
    if not first_dir.is_dir():
        return 2, {"error": f"第一源目录不存在: {first_dir}"}
    second = load_second(second_dir)
    results = []
    for path in sorted(first_dir.glob("*.json")):
        primary = primary_metrics(path)
        code = primary["code"]
        row = {"code": code, "primary": primary, "second": second.get(code)}
        if code not in second:
            row["status"] = "MISSING_SECOND"
        else:
            row.update(compare(primary, second[code]))
        results.append(row)
    for code, payload in second.items():
        if code not in {row["code"] for row in results}:
            results.append({"code": code, "status": "MISSING_PRIMARY", "second": payload})
    ok = bool(results) and all(row["status"] == "MATCH" for row in results)
    summary = {
        "date": date,
        "threshold": THRESHOLD,
        "checked": len(results),
        "match": sum(1 for row in results if row["status"] == "MATCH"),
        "non_match": [row for row in results if row["status"] != "MATCH"],
        "results": results,
    }
    return (0 if ok else 1), summary


def self_test() -> int:
    primary = {
        "code": "600396",
        "report_date": "2026-10-29",
        "revenue": 3_106_477_646.51,
        "net_profit": -98_428_544.27,
        "total_assets": 17_553_772_487.22,
        "equity": 4_518_142_508.87,
    }
    with tempfile.TemporaryDirectory() as tmp:
        base = Path(tmp)
        first = base / "data" / "fundamentals" / "2026-11-19"
        second = base / "second"
        first.mkdir(parents=True)
        second.mkdir()
        payload = {
            "code": "600396",
            "business_date": "2026-11-19",
            "kinds": {
                "Income": {
                    "announced_on": "2026-10-29",
                    "currency": "CNY",
                    "evidence": {"provider": "Sina"},
                    "lines": [
                        {"key": "biztotinco", "value": primary["revenue"]},
                        {"key": "parenetp", "value": primary["net_profit"]},
                    ],
                },
                "Balance": {
                    "announced_on": "2026-10-29",
                    "currency": "CNY",
                    "lines": [
                        {"key": "totasset", "value": primary["total_assets"]},
                        {"key": "righaggr", "value": primary["equity"]},
                    ],
                },
            },
        }
        (first / "600396.json").write_text(json.dumps(payload), encoding="utf8")
        (second / "600396.json").write_text(
            json.dumps(
                {
                    "code": "600396",
                    "report_date": "2026-10-29",
                    "fiscal_period": "Q3",
                    "currency": "CNY",
                    "revenue": primary["revenue"] * 1.002,
                    "net_profit": primary["net_profit"],
                    "total_assets": primary["total_assets"],
                    "equity": primary["equity"],
                    "source": "Sina",
                }
            ),
            encoding="utf8",
        )
        status, summary = run(base, "2026-11-19", second)
        assert status == 0, summary
        assert summary["match"] == 1, summary

        (second / "600396.json").write_text(
            json.dumps(
                {
                    "code": "600396",
                    "report_date": "2026-10-29",
                    "revenue": primary["revenue"] * 1.05,
                    "net_profit": primary["net_profit"],
                    "total_assets": primary["total_assets"],
                    "equity": primary["equity"],
                }
            ),
            encoding="utf8",
        )
        status, summary = run(base, "2026-11-19", second)
        assert status == 1, summary
        assert summary["non_match"][0]["status"] == "DIVERGENT", summary
    print("self-test ok")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", default=str(DEFAULT_ROOT))
    parser.add_argument("--date")
    parser.add_argument("--second-dir")
    parser.add_argument("--json-out")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    if not args.date or not args.second_dir:
        parser.error("--date 和 --second-dir 必填（或 --self-test）")
    status, summary = run(Path(args.root).expanduser(), args.date, Path(args.second_dir).expanduser())
    text = json.dumps(summary, ensure_ascii=False, indent=2)
    if args.json_out:
        Path(args.json_out).write_text(text + "\n", encoding="utf8")
    print(text)
    return status


if __name__ == "__main__":
    raise SystemExit(main())
