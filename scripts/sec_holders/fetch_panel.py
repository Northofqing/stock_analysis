#!/usr/bin/env python3
"""8 期社保组合面板抓取（2024Q4–2026Q3），research-only。

- 列表：每个报告期 ~12-13 页
- 明细：所有报告期股票并集 × 每个报告期
- 原始字节落盘 + sha256 manifest
- 6 线程；已存在文件跳过，可断点续跑

用法：
  python3 scripts/sec_holders/fetch_panel.py --limit 3
  python3 scripts/sec_holders/fetch_panel.py --workers 6
"""
from __future__ import annotations

import argparse
import hashlib
import json
import sys
import time
import urllib.parse
import urllib.request
from concurrent.futures import ThreadPoolExecutor, as_completed
from datetime import datetime, timezone
from pathlib import Path

LIST_URL = "https://data.eastmoney.com/dataapi/zlsj/list"
DETAIL_URL = "https://data.eastmoney.com/dataapi/zlsj/detail"
UA = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/137.0 Safari/537.36"
REFERER = "https://data.eastmoney.com/zlsj/"
DATES = ["2024-12-31", "2025-03-31", "2025-06-30", "2025-09-30",
         "2025-12-31", "2026-03-31", "2026-06-30", "2026-09-30"]


def utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def fetch(url: str, retries: int = 3) -> tuple[int, bytes]:
    last = None
    for attempt in range(retries):
        try:
            req = urllib.request.Request(url, headers={"User-Agent": UA, "Referer": REFERER})
            with urllib.request.urlopen(req, timeout=30) as r:
                return r.status, r.read()
        except Exception as exc:  # noqa: BLE001
            last = exc
            time.sleep(1.0 * (attempt + 1))
    raise RuntimeError(str(last))


def list_params(date: str, page: int) -> dict:
    return {"date": date, "type": "3", "zjc": "0", "pageNum": page,
            "pageSize": 50, "sortField": "HOLD_VALUE", "sortDirec": "1"}


def detail_params(date: str, code: str, page: int) -> dict:
    return {"SHType": "3", "SHCode": "", "SCode": code, "ReportDate": date,
            "sortField": "HOLDER_CODE", "sortDirec": "1", "pageNum": page, "pageSize": 100}


def fetch_lists(raw: Path, dates: list[str], manifest, sleep_s: float) -> dict[str, str]:
    secucode: dict[str, str] = {}
    for date in dates:
        page = 1
        pages = 1
        while page <= pages:
            path = raw / "list" / date / f"page-{page:03d}.json"
            path.parent.mkdir(parents=True, exist_ok=True)
            url = LIST_URL + "?" + urllib.parse.urlencode(list_params(date, page))
            if path.exists():
                payload = path.read_bytes()
            else:
                status, payload = fetch(url)
                path.write_bytes(payload)
                manifest.write(json.dumps({
                    "kind": "panel_list", "date": date, "page": page, "url": url,
                    "http_status": status, "fetched_at": utc_now(),
                    "byte_len": len(payload), "sha256": hashlib.sha256(payload).hexdigest(),
                    "path": str(path),
                }, ensure_ascii=False) + "\n")
                manifest.flush()
                time.sleep(sleep_s)
            d = json.loads(payload.decode("utf-8"))
            if not d.get("success"):
                raise RuntimeError(f"list {date} page {page} failed: {d}")
            pages = int(d.get("pages") or 1)
            for r in d.get("data") or []:
                code = str(r.get("SECURITY_CODE"))
                sc = r.get("SECUCODE")
                if code and sc:
                    secucode[code] = sc
            page += 1
        print(f"[list] {date} pages={pages} union={len(secucode)}", flush=True)
    return secucode


def one_detail(raw: Path, date: str, code: str, sleep_s: float):
    path = raw / "detail" / date / f"{code}-page-001.json"
    if path.exists():
        return None
    path.parent.mkdir(parents=True, exist_ok=True)
    url = DETAIL_URL + "?" + urllib.parse.urlencode(detail_params(date, code, 1))
    status, payload = fetch(url)
    path.write_bytes(payload)
    time.sleep(sleep_s)
    return {
        "kind": "panel_detail", "date": date, "code": code, "url": url,
        "http_status": status, "fetched_at": utc_now(),
        "byte_len": len(payload), "sha256": hashlib.sha256(payload).hexdigest(),
        "path": str(path),
    }


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--raw", default="data/sec_holders/raw")
    ap.add_argument("--dates", default=",".join(DATES))
    ap.add_argument("--sleep", type=float, default=0.15)
    ap.add_argument("--workers", type=int, default=6)
    ap.add_argument("--limit", type=int, default=0)
    args = ap.parse_args()

    raw = Path(args.raw)
    dates = [d.strip() for d in args.dates.split(",") if d.strip()]
    manifest_path = raw / "manifest.jsonl"
    with manifest_path.open("a", encoding="utf-8") as manifest:
        secucode = fetch_lists(raw, dates, manifest, args.sleep)
        codes = sorted(secucode)
        if args.limit:
            codes = codes[: args.limit]
        tasks = [(date, code) for date in dates for code in codes
                 if not (raw / "detail" / date / f"{code}-page-001.json").exists()]
        print(f"[detail] codes={len(codes)} dates={len(dates)} pending={len(tasks)} workers={args.workers}", flush=True)
        ok = fail = 0
        with ThreadPoolExecutor(max_workers=max(1, args.workers)) as ex:
            futs = {ex.submit(one_detail, raw, d, c, args.sleep): (d, c) for d, c in tasks}
            for i, fut in enumerate(as_completed(futs), 1):
                d, c = futs[fut]
                try:
                    rec = fut.result()
                    if rec:
                        manifest.write(json.dumps(rec, ensure_ascii=False) + "\n")
                        manifest.flush()
                        ok += 1
                except Exception as exc:  # noqa: BLE001
                    fail += 1
                    print(f"FAIL {d} {c}: {exc}", file=sys.stderr, flush=True)
                if i % 200 == 0:
                    print(f"[detail] {i}/{len(tasks)} ok={ok} fail={fail}", flush=True)
        print(f"[done] ok={ok} fail={fail}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
