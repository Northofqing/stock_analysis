#!/usr/bin/env python3
"""2026Q3 社保组合持仓：东财组合级明细抓取（research-only）。

这不是生产 provider，也不接入 monitor/主库。
- 证据等级：Tier B（东财二手聚合，原始响应字节落盘 + sha256）。
- 生产/一手复核仍走 Gate A 的巨潮 PDF 通道。
- 任何结论必须标注 Tier B；20 只票核对通过后才能升级。

用法：
  python3 scripts/sec_holders/fetch_eastmoney.py --dates 2026-09-30,2026-06-30
  python3 scripts/sec_holders/fetch_eastmoney.py --dates 2026-09-30 --limit 3
"""
from __future__ import annotations

import argparse
import hashlib
import json
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from datetime import datetime, timezone
from pathlib import Path

LIST_URL = "https://data.eastmoney.com/dataapi/zlsj/list"
DETAIL_URL = "https://data.eastmoney.com/dataapi/zlsj/detail"
UA = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/137.0 Safari/537.36"
REFERER = "https://data.eastmoney.com/zlsj/"


def utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def fetch_bytes(url: str, referer: str, retries: int = 3) -> tuple[int, bytes]:
    last: Exception | None = None
    for attempt in range(retries):
        try:
            req = urllib.request.Request(url, headers={"User-Agent": UA, "Referer": referer})
            with urllib.request.urlopen(req, timeout=30) as resp:
                return resp.status, resp.read()
        except Exception as exc:  # noqa: BLE001 - research probe must keep the typed error
            last = exc
            time.sleep(1.5 * (attempt + 1))
    raise RuntimeError(f"fetch failed after {retries}: {last}")


def save_raw(path: Path, payload: bytes, manifest, *, kind: str, date: str, code: str,
             page: int, url: str, status: int) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(payload)
    digest = hashlib.sha256(payload).hexdigest()
    manifest.write(json.dumps({
        "kind": kind,
        "date": date,
        "code": code,
        "page": page,
        "url": url,
        "http_status": status,
        "fetched_at": utc_now(),
        "byte_len": len(payload),
        "sha256": digest,
        "path": str(path),
    }, ensure_ascii=False) + "\n")
    manifest.flush()


def list_params(date: str, page: int, page_size: int = 50) -> dict:
    return {
        "date": date,
        "type": "3",          # 社保
        "zjc": "0",           # 0 = 全部，不是只重仓
        "pageNum": page,
        "pageSize": page_size,
        "sortField": "HOLD_VALUE",
        "sortDirec": "1",
    }


def detail_params(date: str, code: str, page: int, page_size: int = 100) -> dict:
    return {
        "SHType": "3",
        "SHCode": "",
        "SCode": code,
        "ReportDate": date,
        "sortField": "HOLDER_CODE",
        "sortDirec": "1",
        "pageNum": page,
        "pageSize": page_size,
    }


def load_list(date: str, out: Path, manifest, sleep_s: float, force: bool) -> list[dict]:
    rows: list[dict] = []
    page = 1
    pages = 1
    while page <= pages:
        path = out / "list" / date / f"page-{page:03d}.json"
        url = LIST_URL + "?" + urllib.parse.urlencode(list_params(date, page))
        if path.exists() and not force:
            payload = path.read_bytes()
            status = 200
        else:
            status, payload = fetch_bytes(url, REFERER)
            save_raw(path, payload, manifest, kind="list", date=date, code="", page=page,
                     url=url, status=status)
            time.sleep(sleep_s)
        data = json.loads(payload.decode("utf-8"))
        if not data.get("success"):
            raise RuntimeError(f"list {date} page {page} failed: {data}")
        pages = int(data.get("pages") or 1)
        rows.extend(data.get("data") or [])
        print(f"[list] {date} page {page}/{pages} rows={len(rows)}", flush=True)
        page += 1
    return rows


def fetch_detail(date: str, code: str, out: Path, manifest, sleep_s: float,
                 force: bool) -> int:
    page = 1
    pages = 1
    total = 0
    while page <= pages:
        path = out / "detail" / date / f"{code}-page-{page:03d}.json"
        url = DETAIL_URL + "?" + urllib.parse.urlencode(detail_params(date, code, page))
        if path.exists() and not force:
            payload = path.read_bytes()
            status = 200
        else:
            status, payload = fetch_bytes(url, REFERER)
            save_raw(path, payload, manifest, kind="detail", date=date, code=code, page=page,
                     url=url, status=status)
            time.sleep(sleep_s)
        data = json.loads(payload.decode("utf-8"))
        if isinstance(data, list):
            # 该票在该报告期没有社保组合明细；API 返回 []，不是错误。
            return 0
        if not data.get("success"):
            raise RuntimeError(f"detail {date} {code} page {page} failed: {data}")
        pages = int(data.get("pages") or 1)
        total += len(data.get("data") or [])
        page += 1
    return total


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--dates", default="2026-09-30,2026-06-30")
    ap.add_argument("--out", default="data/sec_holders/raw")
    ap.add_argument("--sleep", type=float, default=0.15)
    ap.add_argument("--limit", type=int, default=0, help="only first N codes, for smoke test")
    ap.add_argument("--force", action="store_true")
    args = ap.parse_args()

    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    manifest_path = out / "manifest.jsonl"
    dates = [d.strip() for d in args.dates.split(",") if d.strip()]

    # 先拉每个报告期的社保股票池；并集用于捕捉“Q2 有、Q3 退出”的票。
    codes: set[str] = set()
    with manifest_path.open("a", encoding="utf-8") as manifest:
        for date in dates:
            rows = load_list(date, out, manifest, args.sleep, args.force)
            date_codes = {str(r.get("SECURITY_CODE")) for r in rows if r.get("SECURITY_CODE")}
            print(f"[list] {date}: stocks={len(date_codes)} rows={len(rows)}", flush=True)
            codes |= date_codes

    ordered = sorted(codes)
    if args.limit:
        ordered = ordered[: args.limit]
    print(f"[detail] codes={len(ordered)} dates={dates}", flush=True)

    with manifest_path.open("a", encoding="utf-8") as manifest:
        for i, code in enumerate(ordered, 1):
            for date in dates:
                try:
                    n = fetch_detail(date, code, out, manifest, args.sleep, args.force)
                except Exception as exc:  # noqa: BLE001
                    print(f"[detail] FAIL {date} {code}: {exc}", file=sys.stderr, flush=True)
                    manifest.write(json.dumps({
                        "kind": "error", "date": date, "code": code,
                        "fetched_at": utc_now(), "error": str(exc),
                    }, ensure_ascii=False) + "\n")
                    manifest.flush()
                    continue
                if i % 50 == 0:
                    print(f"[detail] {i}/{len(ordered)} {code} rows={n}", flush=True)
    print("[done]", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
