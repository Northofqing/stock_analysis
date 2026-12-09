#!/usr/bin/env python3
"""抓取 760 只票的 2026Q3/Q2 前十大流通股东全表（含非社保），research-only。

用途：
- 10 名门槛：new_visible 的下界 = max(0, Q3 shares - Q2 第10名持股)
- exit 的下界 = max(0, Q2 shares - Q3 第10名持股)
- UPDATE_DATE：披露日，用于事件研究
- 与社保 detail 逐字段交叉核对

输出：data/sec_holders/raw/top10/<date>/<code>.json + manifest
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

BASE = "https://datacenter.eastmoney.com/securities/api/data/v1/get"
UA = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/137.0 Safari/537.36"
REFERER = "https://emweb.securities.eastmoney.com/"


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


def one(date: str, code: str, sc: str, out: Path, sleep_s: float, force: bool):
    path = out / date / f"{code}.json"
    path.parent.mkdir(parents=True, exist_ok=True)
    if path.exists() and not force:
        return None
    params = {
        "reportName": "RPT_F10_EH_FREEHOLDERS",
        "columns": "HOLDER_RANK,HOLDER_NAME,HOLD_NUM,UPDATE_DATE,HOLDER_NEW,HOLDER_CODE",
        "filter": f'(SECUCODE="{sc}")(END_DATE=\'{date}\')',
        "pageNumber": 1,
        "pageSize": 100,
        "sortTypes": "1",
        "sortColumns": "HOLDER_RANK",
        "source": "HSF10",
        "client": "PC",
    }
    url = BASE + "?" + urllib.parse.urlencode(params)
    status, payload = fetch(url)
    path.write_bytes(payload)
    time.sleep(sleep_s)
    return {
        "kind": "top10", "date": date, "code": code, "secucode": sc,
        "url": url, "http_status": status, "fetched_at": utc_now(),
        "byte_len": len(payload), "sha256": hashlib.sha256(payload).hexdigest(),
        "path": str(path),
    }


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--raw", default="data/sec_holders/raw")
    ap.add_argument("--dates", default="2026-09-30,2026-06-30")
    ap.add_argument("--sleep", type=float, default=0.2)
    ap.add_argument("--workers", type=int, default=6)
    ap.add_argument("--limit", type=int, default=0)
    ap.add_argument("--force", action="store_true")
    args = ap.parse_args()

    raw = Path(args.raw)
    secucode: dict[str, str] = {}
    for p in sorted(raw.glob("list/*/page-*.json")):
        d = json.loads(p.read_text())
        for r in d.get("data") or []:
            code = str(r.get("SECURITY_CODE"))
            sc = r.get("SECUCODE")
            if code and sc:
                secucode[code] = sc
    codes = sorted(secucode)
    if args.limit:
        codes = codes[: args.limit]
    dates = [d.strip() for d in args.dates.split(",") if d.strip()]
    out = raw / "top10"
    tasks = [(d, c, secucode[c]) for d in dates for c in codes
             if args.force or not (out / d / f"{c}.json").exists()]
    print("codes", len(codes), "dates", dates, "pending", len(tasks), "workers", args.workers, flush=True)

    ok = 0
    fail = 0
    with (raw / "manifest.jsonl").open("a", encoding="utf-8") as mf:
        with ThreadPoolExecutor(max_workers=max(1, args.workers)) as ex:
            futs = {ex.submit(one, d, c, sc, out, args.sleep, args.force): (d, c)
                    for d, c, sc in tasks}
            for i, fut in enumerate(as_completed(futs), 1):
                d, c = futs[fut]
                try:
                    rec = fut.result()
                    if rec:
                        mf.write(json.dumps(rec, ensure_ascii=False) + "\n")
                        mf.flush()
                        ok += 1
                except Exception as exc:  # noqa: BLE001
                    fail += 1
                    print(f"FAIL {d} {c}: {exc}", file=sys.stderr, flush=True)
                if i % 100 == 0:
                    print(f"{i}/{len(tasks)} ok={ok} fail={fail}", flush=True)
    print("done ok", ok, "fail", fail, flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
