#!/usr/bin/env python3
"""ExternalV1 InstitutionalHoldings 客户端（Python gRPC，mTLS）。

用途：
- 盘后从 Windows ExternalV1 拉 2026Q3/历史 InstitutionalHoldings
- 校验 rank<=10、A 股、holder_type、去重
- 写 institutional_holdings PIT（rank 入主键）
- --fixture 用于 Gate C 回放，不需要端点

用法：
  python3 scripts/sec_holders/grpc_institutional.py --report-date 2026-09-30 --endpoint 127.0.0.1:50052
  python3 scripts/sec_holders/grpc_institutional.py --report-date 2026-09-30 --fixture data/sec_holders/fixture_2026Q3.json
"""
from __future__ import annotations

import argparse
import base64
import json
import sqlite3
import sys
import time
import uuid
from collections import Counter
from datetime import datetime, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent / "gen"))
import grpc  # noqa: E402
import market_pb2 as pb  # noqa: E402
import market_pb2_grpc as pbg  # noqa: E402

DB = "data/sec_holders/sec_holders_panel.sqlite"
RUNTIME = Path.home() / ".local/share/stock-analysis-runtime/client-bundle"
HOLDER_TYPES = ("social", "basic_pension", "pension_product")
A_PREFIXES = ("000", "001", "002", "003", "300", "301", "302", "600", "601", "603", "605", "688", "689", "920")

SCHEMA = """
CREATE TABLE IF NOT EXISTS institutional_holdings(
  report_date TEXT NOT NULL,
  code TEXT NOT NULL,
  name TEXT,
  rank INTEGER NOT NULL,
  holder_name TEXT NOT NULL,
  holder_type TEXT NOT NULL,
  holder_type_rule_version TEXT,
  shares REAL NOT NULL,
  free_float_ratio REAL,
  notice_date TEXT,
  source_at TEXT,
  observed_at TEXT,
  source_url TEXT,
  raw_sha256 TEXT,
  revision TEXT,
  provider TEXT,
  PRIMARY KEY(report_date, code, rank, holder_name)
);
CREATE TABLE IF NOT EXISTS institutional_holdings_history(
  report_date TEXT NOT NULL,
  code TEXT NOT NULL,
  name TEXT,
  rank INTEGER NOT NULL,
  holder_name TEXT NOT NULL,
  holder_type TEXT NOT NULL,
  holder_type_rule_version TEXT,
  shares REAL NOT NULL,
  free_float_ratio REAL,
  notice_date TEXT,
  source_at TEXT,
  observed_at TEXT,
  source_url TEXT,
  raw_sha256 TEXT,
  revision TEXT,
  provider TEXT,
  PRIMARY KEY(report_date, code, rank, holder_name, revision)
);
"""


def now_utc():
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def unb64(s):
    return json.loads(base64.b64decode(s).decode("utf-8"))


def is_a_share(code: str) -> bool:
    return code.startswith(A_PREFIXES) and not code.startswith(("200", "201", "900"))


def quarter_end(d: str) -> bool:
    return d[5:] in ("03-31", "06-30", "09-30", "12-31")


def build_proto_request(report_date, cursor, limit):
    inner = {"report_date": report_date, "holder_types": list(HOLDER_TYPES),
             "cursor": cursor, "limit": limit}
    return pb.QueryRequest(
        context=pb.RequestContext(protocol_version=1, request_id=str(uuid.uuid4())),
        payload=pb.CanonicalPayload(
            schema="magic.market.institutional_holdings.request",
            schema_version=1,
            content_type="application/json; charset=utf-8",
            data=json.dumps(inner, ensure_ascii=False).encode("utf-8"),
        ),
    )


def grpc_channel(endpoint, ca, cert, key, authority):
    creds = grpc.ssl_channel_credentials(
        root_certificates=Path(ca).read_bytes(),
        private_key=Path(key).read_bytes(),
        certificate_chain=Path(cert).read_bytes(),
    )
    return grpc.secure_channel(endpoint, creds, options=[
        ("grpc.ssl_target_name_override", authority),
        ("grpc.default_authority", authority),
    ])


def extract_proto_page(resp, report_date):
    rows = []
    cursor = None
    for rec in resp.records:
        payload = json.loads(rec.data.decode("utf-8"))
        cursor = payload.get("next_cursor", cursor)
        norm = normalize_record(payload, report_date)
        if isinstance(norm, list):
            rows.extend(norm)
        else:
            rows.append(norm)
    return rows, bool(resp.complete), cursor


def normalize_record(payload, report_date, fallback_name=""):
    # payload 可能是单条 holding，也可能是含 records 的页对象
    if "instrument" not in payload and "records" in payload:
        return [normalize_record(x, report_date, fallback_name) for x in payload["records"]]
    inst = payload.get("instrument") or {}
    code = str(inst.get("code") or payload.get("code") or "")
    name = payload.get("name") or fallback_name or code
    rank = int(payload.get("rank") or 0)
    shares = float(payload.get("shares") or 0)
    ffr = payload.get("free_float_ratio")
    if ffr is not None:
        ffr = float(ffr)
        if ffr > 1.0:
            ffr = ffr / 100.0
    ev = payload.get("evidence") or {}
    return {
        "report_date": payload.get("report_date") or report_date,
        "code": code,
        "name": name,
        "rank": rank,
        "holder_name": (payload.get("holder_name") or "").strip(),
        "holder_type": payload.get("holder_type") or "",
        "holder_type_rule_version": payload.get("holder_type_rule_version"),
        "shares": shares,
        "free_float_ratio": ffr,
        "notice_date": payload.get("update_date") or payload.get("notice_date"),
        "source_at": payload.get("source_at") or ev.get("source_at"),
        "observed_at": payload.get("observed_at") or ev.get("observed_at") or now_utc(),
        "source_url": payload.get("source_url"),
        "raw_sha256": payload.get("raw_sha256"),
        "revision": payload.get("revision"),
        "provider": ev.get("provider") or "Eastmoney",
    }


def extract_page(resp, report_date):
    rows = []
    cursor = None
    for rec in resp.get("records") or []:
        data = rec.get("data")
        if not data:
            continue
        payload = unb64(data)
        if isinstance(payload, dict):
            cursor = payload.get("next_cursor", cursor)
        norm = normalize_record(payload, report_date)
        if isinstance(norm, list):
            rows.extend(norm)
        else:
            rows.append(norm)
    return rows, resp.get("complete", False), cursor


def validate(rows, report_date):
    errors = []
    seen = set()
    clean = []
    if not rows:
        return [], ["empty holdings result"]
    if len(rows) < 100:
        return [], [f"too few holdings: {len(rows)}"]
    for r in rows:
        if r["report_date"] != report_date:
            errors.append(f"report_date mismatch {r['report_date']} != {report_date}")
        if not quarter_end(r["report_date"]):
            errors.append(f"not quarter end: {r['report_date']}")
        if not r["code"] or not is_a_share(r["code"]):
            errors.append(f"non A-share/empty code: {r['code']}")
        if not (1 <= r["rank"] <= 10):
            errors.append(f"rank out of 1..10: {r['code']} {r['rank']}")
        if r["shares"] <= 0:
            errors.append(f"shares<=0: {r['code']} {r['holder_name']}")
        if r["holder_type"] not in HOLDER_TYPES:
            errors.append(f"bad holder_type: {r['holder_type']} {r['holder_name']}")
        if not r["holder_name"]:
            errors.append(f"empty holder_name: {r['code']}")
        key = (r["report_date"], r["code"], r["rank"], r["holder_name"])
        if key in seen:
            errors.append(f"duplicate key: {key}")
        seen.add(key)
        clean.append(r)
    return clean, errors


def write_pit(rows, db):
    con = sqlite3.connect(db)
    con.executescript(SCHEMA)
    dates = {r["report_date"] for r in rows}
    if not rows or len(dates) != 1:
        con.close()
        raise ValueError("empty or mixed-report snapshot")
    report_date = next(iter(dates))
    prev = con.execute(
        "select max(report_date) from institutional_holdings where report_date < ?",
        (report_date,)).fetchone()[0]
    if prev:
        prev_count = con.execute(
            "select count(*) from institutional_holdings where report_date=?", (prev,)).fetchone()[0]
        if prev_count and len(rows) < prev_count * 0.8:
            con.close()
            raise ValueError(
                f"row-count anomaly: {report_date}={len(rows)} vs {prev}={prev_count} (<80%)")
    same_count = con.execute(
        "select count(*) from institutional_holdings where report_date=?", (report_date,)).fetchone()[0]
    if same_count and len(rows) < same_count * 0.8:
        con.close()
        raise ValueError(
            f"row-count anomaly: {report_date}={len(rows)} vs prior revision={same_count} (<80%)")
    cols = {r[1] for r in con.execute("pragma table_info(institutional_holdings)")}
    if "holder_type_rule_version" not in cols:
        con.execute("alter table institutional_holdings add column holder_type_rule_version TEXT")
    con.execute("create index if not exists idx_institutional_holdings_date_type_code "
                "on institutional_holdings(report_date,holder_type,code)")
    con.execute("create index if not exists idx_institutional_holdings_history_date "
                "on institutional_holdings_history(report_date,revision)")
    names = {}
    for code, name in con.execute("select code,max(name) from top10_event group by code"):
        names[code] = name
    for code, name in con.execute("select code, max(name) from stock_period group by code"):
        names.setdefault(code, name)
    for d in {r["report_date"] for r in rows}:
        con.execute("delete from institutional_holdings where report_date=?", (d,))
    values = []
    for r in rows:
        r["name"] = names.get(r["code"]) or r["name"] or r["code"]
        values.append((r["report_date"], r["code"], r["name"], r["rank"], r["holder_name"],
                       r["holder_type"], r["holder_type_rule_version"], r["shares"],
                       r["free_float_ratio"], r["notice_date"], r["source_at"], r["observed_at"],
                       r["source_url"], r["raw_sha256"], r["revision"], r["provider"]))
    con.executemany(
        "insert or replace into institutional_holdings("
        "report_date,code,name,rank,holder_name,holder_type,holder_type_rule_version,"
        "shares,free_float_ratio,notice_date,source_at,observed_at,source_url,raw_sha256,revision,provider)"
        " values (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)", values)
    con.executemany(
        "insert or replace into institutional_holdings_history values (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        values)
    con.commit()
    con.close()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--report-date", required=True)
    ap.add_argument("--endpoint", default="127.0.0.1:50052")
    ap.add_argument("--authority", default="magic-market.local")
    ap.add_argument("--cacert", default=str(RUNTIME / "ca.pem"))
    ap.add_argument("--cert", default=str(RUNTIME / "client.pem"))
    ap.add_argument("--key", default=str(RUNTIME / "client-key.pem"))
    ap.add_argument("--bearer-token-file", default=str(RUNTIME / "bearer-token.txt"))
    ap.add_argument("--timeout", type=int, default=300)
    ap.add_argument("--limit", type=int, default=500)
    ap.add_argument("--fixture", default=None, help="JSON file: {records:[...], complete:true} or decoded holding list")
    ap.add_argument("--db", default=DB)
    ap.add_argument("--out", default=None)
    ap.add_argument("--dry-run", action="store_true")
    args = ap.parse_args()

    if not quarter_end(args.report_date):
        raise SystemExit("report-date must be quarter end")

    all_rows = []
    pages = 0
    if args.fixture:
        payload = json.loads(Path(args.fixture).read_text(encoding="utf-8"))
        if isinstance(payload, list):
            rows = [normalize_record(x, args.report_date) for x in payload]
            complete = True
        else:
            rows, complete, _ = extract_page(payload, args.report_date)
        all_rows.extend(rows)
        print(f"[fixture] rows={len(rows)} complete={complete}")
    else:
        token = Path(args.bearer_token_file).read_text(encoding="utf-8").strip()
        md = (("authorization", f"Bearer {token}"),)
        ch = grpc_channel(args.endpoint, args.cacert, args.cert, args.key, args.authority)
        stub = pbg.MarketDataServiceStub(ch)
        cursor = None
        pages = 0
        restarted = False
        while True:
            pages += 1
            try:
                resp = stub.InstitutionalHoldings(build_proto_request(args.report_date, cursor, args.limit),
                                                  timeout=args.timeout, metadata=md)
            except grpc.RpcError as e:
                details = e.details() or ""
                if (e.code() == grpc.StatusCode.INVALID_ARGUMENT and "invalid_cursor" in details
                        and pages > 1 and not restarted):
                    print("[retry] invalid_cursor -> restart from page 1")
                    all_rows = []
                    cursor = None
                    pages = 0
                    restarted = True
                    continue
                print(f"[fail-closed] code={e.code().name} details={details}")
                raise SystemExit(3)
            rows, complete, next_cursor = extract_proto_page(resp, args.report_date)
            all_rows.extend(rows)
            print(f"[page {pages}] rows={len(rows)} complete={complete} cursor={next_cursor}")
            if complete:
                break
            if not next_cursor or next_cursor == cursor:
                raise SystemExit("incomplete response without next_cursor")
            cursor = next_cursor
            time.sleep(1.05)

    clean, errors = validate(all_rows, args.report_date)
    if errors:
        print("VALIDATION ERRORS:")
        for e in errors[:50]:
            print(" -", e)
        raise SystemExit(1)

    print("total", len(clean), Counter(r["holder_type"] for r in clean))
    print("unique codes", len({r["code"] for r in clean}))
    out = args.out or f"data/sec_holders/institutional_{args.report_date}.json"
    Path(out).write_text(json.dumps(clean, ensure_ascii=False, indent=1), encoding="utf-8")
    meta = {
        "report_date": args.report_date,
        "rows": len(clean),
        "unique_codes": len({r["code"] for r in clean}),
        "by_type": dict(Counter(r["holder_type"] for r in clean)),
        "pages": pages,
        "complete": True,
        "generated_at": now_utc(),
        "source": "ExternalV1 op68 InstitutionalHoldings",
    }
    meta_path = Path(out).with_name(Path(out).stem + ".meta.json")
    meta_path.write_text(json.dumps(meta, ensure_ascii=False, indent=1), encoding="utf-8")
    print("wrote", out)
    print("wrote", meta_path)
    if not args.dry_run:
        try:
            write_pit(clean, args.db)
        except ValueError as e:
            print(f"[fail-closed] {e}")
            raise SystemExit(3)
        print("wrote PIT", args.db)


if __name__ == "__main__":
    main()
