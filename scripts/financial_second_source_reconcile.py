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
import urllib.parse
import urllib.request
from datetime import datetime
from pathlib import Path

DEFAULT_ROOT = Path("/Users/zhangzhen/.local/share/stock-analysis-runtime")
THRESHOLD = 0.01  # 相对差 1%

REVENUE_KEYS = ("biztotinco", "bizinco")
NET_PROFIT_KEYS = ("parenetp", "netprofit")
TOTAL_ASSETS_KEYS = ("totasset",)
EQUITY_KEYS = ("righaggr", "totequity")


EASTMONEY_ENDPOINT = "https://datacenter.eastmoney.com/securities/api/data/v1/get"


def fiscal_period(report_date: str) -> str | None:
    try:
        month_day = report_date[5:10]
    except (TypeError, IndexError):
        return None
    return {"03-31": "Q1", "06-30": "H1", "09-30": "Q3", "12-31": "FY"}.get(month_day)


def fetch_eastmoney(code: str, timeout: float = 10.0) -> dict:
    """东方财富第二源：营收/归母净利/报告期（单季累计值）。"""
    params = {
        "reportName": "RPT_LICO_FN_CPD",
        "columns": "ALL",
        "filter": f'(SECURITY_CODE="{code}")',
        "pageNumber": "1",
        "pageSize": "5",
        "sortColumns": "REPORTDATE",
        "sortTypes": "-1",
    }
    url = EASTMONEY_ENDPOINT + "?" + urllib.parse.urlencode(params)
    request = urllib.request.Request(
        url,
        headers={
            "User-Agent": "Mozilla/5.0",
            "Referer": "https://data.eastmoney.com/",
        },
    )
    with urllib.request.urlopen(request, timeout=timeout) as response:
        payload = json.loads(response.read().decode("utf8"))
    if not payload.get("success"):
        raise RuntimeError(payload.get("message") or "eastmoney query failed")
    rows = ((payload.get("result") or {}).get("data")) or []
    if not rows:
        raise RuntimeError("eastmoney returned no rows")
    row = rows[0]
    report_date = (row.get("REPORTDATE") or "")[:10]
    assets = None
    equity = None
    try:
        balance_params = {
            "reportName": "RPT_DMSK_FN_BALANCE",
            "columns": "ALL",
            "filter": f'(SECURITY_CODE="{code}")',
            "pageNumber": "1",
            "pageSize": "5",
            "sortColumns": "REPORT_DATE",
            "sortTypes": "-1",
        }
        balance_url = EASTMONEY_ENDPOINT + "?" + urllib.parse.urlencode(balance_params)
        balance_req = urllib.request.Request(
            balance_url,
            headers={
                "User-Agent": "Mozilla/5.0",
                "Referer": "https://data.eastmoney.com/",
            },
        )
        with urllib.request.urlopen(balance_req, timeout=timeout) as response:
            balance_payload = json.loads(response.read().decode("utf8"))
        balance_rows = ((balance_payload.get("result") or {}).get("data")) or []
        # 资产负债表必须取与利润表同一报告期；取最新一行会把跨期数据当同期。
        balance_row = next(
            (
                item
                for item in balance_rows
                if (item.get("REPORT_DATE") or item.get("REPORTDATE") or "")[:10]
                == report_date
            ),
            None,
        )
        if balance_row is not None:
            assets = balance_row.get("TOTAL_ASSETS")
            equity = balance_row.get("TOTAL_EQUITY")
    except Exception as error:
        print(f"{code} 资产负债表取数失败: {error}", file=sys.stderr)
    return {
        "code": code,
        "report_date": report_date,
        "fiscal_period": fiscal_period(report_date),
        "currency": "CNY",
        "revenue": row.get("TOTAL_OPERATE_INCOME"),
        "net_profit": row.get("PARENT_NETPROFIT"),
        "total_assets": assets,
        "equity": equity,
        "source": "Eastmoney",
    }


def write_eastmoney_second_dir(root: Path, date: str, second_dir: Path) -> int:
    first_dir = root / "data" / "fundamentals" / date
    if not first_dir.is_dir():
        raise RuntimeError(f"第一源目录不存在: {first_dir}")
    second_dir.mkdir(parents=True, exist_ok=True)
    written = 0
    for path in sorted(first_dir.glob("*.json")):
        code = path.stem
        try:
            payload = fetch_eastmoney(code)
        except Exception as error:
            print(f"{code} 取数失败: {error}", file=sys.stderr)
            continue
        (second_dir / f"{code}.json").write_text(
            json.dumps(payload, ensure_ascii=False, indent=2) + "\n",
            encoding="utf8",
        )
        written += 1
    return written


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
    income_period = income.get("report_period") or income.get("announced_on")
    balance_period = balance.get("report_period") or balance.get("announced_on")
    return {
        "code": str(payload.get("code") or path.stem),
        "report_date": income_period or balance_period,
        "income_report_date": income_period,
        "balance_report_date": balance_period,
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
    divergent = [name for name, item in fields.items() if item["relative_diff"] is not None and item["relative_diff"] > THRESHOLD]
    missing = [name for name, item in fields.items() if item["relative_diff"] is None]
    primary_income = primary.get("income_report_date")
    primary_balance = primary.get("balance_report_date")
    primary_mismatch = bool(
        primary_income and primary_balance and primary_income != primary_balance
    )
    if missing:
        # 四项必须同报告期齐全；缺资产/权益时营收净利吻合也不能叫 MATCH。
        status = "MISSING_VALUES"
    elif primary_mismatch:
        # 利润表与资产负债表跨期：即使四项数值相等也不能判 MATCH。
        status = "PERIOD_MISMATCH"
    elif not primary.get("report_date") or not second.get("report_date"):
        # 报告期无法核对，不能判 MATCH。
        status = "MISSING_VALUES"
    elif divergent:
        status = "DIVERGENT"
    elif primary.get("report_date") and second.get("report_date") and primary["report_date"] != second["report_date"]:
        status = "PERIOD_MISMATCH"
    else:
        status = "MATCH"
    return {
        "status": status,
        "fields": fields,
        "divergent": divergent,
        "missing": missing,
        "primary_period_mismatch": primary_mismatch,
    }


def load_second(second_dir: Path) -> dict[str, dict]:
    out: dict[str, dict] = {}
    if not second_dir.is_dir():
        return out
    for path in sorted(second_dir.glob("*.json")):
        payload = json.loads(path.read_text(encoding="utf8"))
        code = str(payload.get("code") or path.stem)
        out[code] = payload
    return out


def apply_fiscal_period(root: Path, date: str, second_dir: Path) -> int:
    """把第二源的报告期填进第一源缓存（只补 fiscal_period，不改数值）。"""
    first_dir = root / "data" / "fundamentals" / date
    if not first_dir.is_dir() or not second_dir.is_dir():
        return 0
    updated = 0
    for path in sorted(first_dir.glob("*.json")):
        second_path = second_dir / path.name
        if not second_path.is_file():
            continue
        try:
            primary = json.loads(path.read_text(encoding="utf8"))
            second = json.loads(second_path.read_text(encoding="utf8"))
        except (OSError, ValueError):
            continue
        period = second.get("fiscal_period")
        if not period:
            continue
        changed = False
        for kind in (primary.get("kinds") or {}).values():
            if isinstance(kind, dict) and not kind.get("fiscal_period"):
                kind["fiscal_period"] = period
                kind["fiscal_period_source"] = "eastmoney"
                changed = True
        if changed:
            path.write_text(
                json.dumps(primary, ensure_ascii=False, indent=2) + "\n",
                encoding="utf8",
            )
            updated += 1
    return updated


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

        # 缺资产/权益：营收净利吻合也不能判 MATCH
        (second / "600396.json").write_text(
            json.dumps(
                {
                    "code": "600396",
                    "report_date": "2026-10-29",
                    "currency": "CNY",
                    "revenue": primary["revenue"],
                    "net_profit": primary["net_profit"],
                    "total_assets": None,
                    "equity": None,
                }
            ),
            encoding="utf8",
        )
        status, summary = run(base, "2026-11-19", second)
        assert status == 1, summary
        assert summary["non_match"][0]["status"] == "MISSING_VALUES", summary

        # 四项全等但报告期不同：PERIOD_MISMATCH
        (second / "600396.json").write_text(
            json.dumps(
                {
                    "code": "600396",
                    "report_date": "2026-06-30",
                    "currency": "CNY",
                    "revenue": primary["revenue"],
                    "net_profit": primary["net_profit"],
                    "total_assets": primary["total_assets"],
                    "equity": primary["equity"],
                }
            ),
            encoding="utf8",
        )
        status, summary = run(base, "2026-11-19", second)
        assert status == 1, summary
        assert summary["non_match"][0]["status"] == "PERIOD_MISMATCH", summary

        # 主源自身跨期：利润表 Q3、资产负债表 Q2；第二源取 Q3，四项全等
        # 也不能 MATCH。
        payload["kinds"]["Balance"]["announced_on"] = "2026-06-30"
        (first / "600396.json").write_text(json.dumps(payload), encoding="utf8")
        (second / "600396.json").write_text(
            json.dumps(
                {
                    "code": "600396",
                    "report_date": "2026-10-29",
                    "currency": "CNY",
                    "revenue": primary["revenue"],
                    "net_profit": primary["net_profit"],
                    "total_assets": primary["total_assets"],
                    "equity": primary["equity"],
                }
            ),
            encoding="utf8",
        )
        status, summary = run(base, "2026-11-19", second)
        assert status == 1, summary
        assert summary["non_match"][0]["status"] == "PERIOD_MISMATCH", summary
        assert summary["non_match"][0]["primary_period_mismatch"] is True, summary
    print("self-test ok")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", default=str(DEFAULT_ROOT))
    parser.add_argument("--date")
    parser.add_argument("--second-dir")
    parser.add_argument("--json-out")
    parser.add_argument(
        "--fetch-eastmoney",
        action="store_true",
        help="先用 Eastmoney 拉第二源 JSON 到 --second-dir，再对账",
    )
    parser.add_argument(
        "--apply-fiscal-period",
        action="store_true",
        help="把第二源 fiscal_period 补进第一源缓存（只补空值）",
    )
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    if not args.date or not args.second_dir:
        parser.error("--date 和 --second-dir 必填（或 --self-test）")
    root = Path(args.root).expanduser()
    second_dir = Path(args.second_dir).expanduser()
    if args.fetch_eastmoney:
        written = write_eastmoney_second_dir(root, args.date, second_dir)
        print(f"eastmoney second-source written={written} dir={second_dir}")
    if args.apply_fiscal_period:
        updated = apply_fiscal_period(root, args.date, second_dir)
        print(f"fiscal_period filled={updated}")
    status, summary = run(root, args.date, second_dir)
    text = json.dumps(summary, ensure_ascii=False, indent=2)
    if args.json_out:
        Path(args.json_out).write_text(text + "\n", encoding="utf8")
    print(text)
    return status


if __name__ == "__main__":
    raise SystemExit(main())
