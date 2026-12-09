#!/usr/bin/env python3
"""抓取 760 只社保持仓票的东财 F10 行业（EM2016 / CSRC），research-only。

输入：data/sec_holders/raw/list/*/page-*.json 里的 SECUCODE
输出：data/sec_holders/raw/f10_basic/<code>.json + manifest.jsonl
"""
from __future__ import annotations

import argparse
import hashlib
import json
import sys
import time
import urllib.parse
import urllib.request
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
            time.sleep(1.5 * (attempt + 1))
    raise RuntimeError(f"fetch failed: {last}")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--raw", default="data/sec_holders/raw")
    ap.add_argument("--sleep", type=float, default=0.2)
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
    print("codes", len(codes), flush=True)

    out = raw / "f10_basic"
    out.mkdir(parents=True, exist_ok=True)
    manifest = raw / "manifest.jsonl"
    ok = 0
    with manifest.open("a", encoding="utf-8") as mf:
        for i, code in enumerate(codes, 1):
            path = out / f"{code}.json"
            if path.exists() and not args.force:
                ok += 1
                continue
            sc = secucode[code]
            params = {
                "reportName": "RPT_F10_BASIC_ORGINFO",
                "columns": "SECUCODE,SECURITY_CODE,SECURITY_NAME_ABBR,EM2016,INDUSTRYCSRC1,BOARD_NAME_LEVEL,INDUSTRYCSRC1,ORG_NAME,MAIN_BUSINESS",
                "filter": f'(SECUCODE="{sc}")',
                "pageNumber": 1,
                "pageSize": 5,
                "source": "HSF10",
                "client": "PC",
            }
            url = BASE + "?" + urllib.parse.urlencode(params)
            try:
                status, payload = fetch(url)
                path.write_bytes(payload)
                mf.write(json.dumps({
                    "kind": "f10_basic", "code": code, "secucode": sc,
                    "url": url, "http_status": status, "fetched_at": utc_now(),
                    "byte_len": len(payload), "sha256": hashlib.sha256(payload).hexdigest(),
                    "path": str(path),
                }, ensure_ascii=False) + "\n")
                mf.flush()
                ok += 1
                time.sleep(args.sleep)
            except Exception as exc:  # noqa: BLE001
                print(f"FAIL {code}: {exc}", file=sys.stderr, flush=True)
            if i % 100 == 0:
                print(f"{i}/{len(codes)} ok={ok}", flush=True)
    print("done ok", ok, flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
