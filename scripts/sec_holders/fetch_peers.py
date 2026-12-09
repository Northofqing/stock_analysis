#!/usr/bin/env python3
"""抓取基金/QFII/社保/保险的 2026Q3/Q2 股票级汇总（research-only）。

type: 1=基金 2=QFII 3=社保 5=保险
输出：data/sec_holders/raw/peers/<type>/<date>/page-*.json + manifest
"""
from __future__ import annotations

import argparse
import hashlib
import json
import time
import urllib.parse
import urllib.request
from datetime import datetime, timezone
from pathlib import Path

BASE = "https://data.eastmoney.com/dataapi/zlsj/list"
UA = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/137.0 Safari/537.36"
REFERER = "https://data.eastmoney.com/zlsj/"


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
            time.sleep(1.5 * (attempt + 1))
    raise RuntimeError(str(last))


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--raw", default="data/sec_holders/raw")
    ap.add_argument("--types", default="1,2,3,5")
    ap.add_argument("--dates", default="2026-09-30,2026-06-30")
    ap.add_argument("--sleep", type=float, default=0.15)
    args = ap.parse_args()

    raw = Path(args.raw)
    manifest = raw / "manifest.jsonl"
    types = [t.strip() for t in args.types.split(",") if t.strip()]
    dates = [d.strip() for d in args.dates.split(",") if d.strip()]

    with manifest.open("a", encoding="utf-8") as mf:
        for t in types:
            for date in dates:
                page = 1
                pages = 1
                rows = 0
                while page <= pages:
                    path = raw / "peers" / t / date / f"page-{page:03d}.json"
                    path.parent.mkdir(parents=True, exist_ok=True)
                    params = {
                        "date": date, "type": t, "zjc": "0", "pageNum": page,
                        "pageSize": 50, "sortField": "HOLD_VALUE", "sortDirec": "1",
                    }
                    url = BASE + "?" + urllib.parse.urlencode(params)
                    if path.exists():
                        payload = path.read_bytes()
                        status = 200
                    else:
                        status, payload = fetch(url)
                        path.write_bytes(payload)
                        mf.write(json.dumps({
                            "kind": "peer_list", "type": t, "date": date, "page": page,
                            "url": url, "http_status": status, "fetched_at": utc_now(),
                            "byte_len": len(payload), "sha256": hashlib.sha256(payload).hexdigest(),
                            "path": str(path),
                        }, ensure_ascii=False) + "\n")
                        mf.flush()
                        time.sleep(args.sleep)
                    d = json.loads(payload.decode("utf-8"))
                    if not d.get("success"):
                        raise RuntimeError(f"peer {t} {date} page {page} failed: {d}")
                    pages = int(d.get("pages") or 1)
                    rows += len(d.get("data") or [])
                    page += 1
                print(f"type={t} date={date} rows={rows} pages={pages}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
