#!/usr/bin/env python3
"""Gate P1 data parity: global critical evidence vs side-table index.

Old global `has_base` used a full scan of `news_ai_global_critical_v1` and
compared the complete NewsBaseIdentity (provider, item_id, text_revision).
Old `has_equity_base` used the same scan and matched text_revision only.

This script checks that the derived index contains exactly the same decision
sets, without invoking the old O(n) function per row.

Usage:
  python3 scripts/global_base_parity.py --db <stock_analysis.db>
Exit 0 only when all sets/counts match.
"""
import argparse
import sqlite3

TRIPLE = (
    "json_extract(g.evidence_json,'$.identity.news_base.provider')",
    "json_extract(g.evidence_json,'$.identity.news_base.item_id')",
    "json_extract(g.evidence_json,'$.identity.news_base.text_revision')",
)


def rows(con, sql):
    return con.execute(sql).fetchall()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--db", required=True)
    args = ap.parse_args()
    con = sqlite3.connect(f"file:{args.db}?mode=ro", uri=True)
    con.row_factory = sqlite3.Row

    global_count = con.execute(
        "SELECT COUNT(*) FROM news_ai_global_critical_v1"
    ).fetchone()[0]
    index_count = con.execute(
        "SELECT COUNT(*) FROM news_ai_global_critical_base_v1"
    ).fetchone()[0]
    if global_count != index_count:
        print(f"FAIL count: global={global_count} index={index_count}")
        return 1

    # Exact triple set: both sides must be identical.
    old_exact = {
        (r[0], r[1], r[2])
        for r in rows(
            con,
            f"SELECT {TRIPLE[0]}, {TRIPLE[1]}, {TRIPLE[2]} "
            "FROM news_ai_global_critical_v1 g "
            "WHERE json_extract(g.evidence_json,'$.identity.news_base.provider') IS NOT NULL",
        )
    }
    new_exact = {
        (r[0], r[1], r[2])
        for r in rows(
            con,
            "SELECT provider,item_id,text_revision "
            "FROM news_ai_global_critical_base_v1",
        )
    }
    missing = old_exact - new_exact
    extra = new_exact - old_exact
    if missing or extra:
        print(f"FAIL exact: missing={len(missing)} extra={len(extra)}")
        return 1

    # Text-revision set: old has_equity_base matched revision only.
    old_text = {
        r[0]
        for r in rows(
            con,
            "SELECT json_extract(evidence_json,'$.identity.news_base.text_revision') "
            "FROM news_ai_global_critical_v1 "
            "WHERE json_extract(evidence_json,'$.identity.news_base.text_revision') IS NOT NULL",
        )
    }
    new_text = {
        r[0]
        for r in rows(
            con, "SELECT text_revision FROM news_ai_global_critical_base_v1"
        )
    }
    if old_text != new_text:
        print(
            f"FAIL text: missing={len(old_text-new_text)} extra={len(new_text-old_text)}"
        )
        return 1

    print(
        f"PASS parity rows={global_count} exact_keys={len(old_exact)} "
        f"text_revisions={len(old_text)}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
