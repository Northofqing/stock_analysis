#!/usr/bin/env python3
"""Score the pre-registered agent-text ablation.

Rubric and decision rule: docs/audits/2026-12-12-agent-text-audit/PRE-REGISTRATION.md.
Input: JSON list of runs
  [{"id","task":"T1"|"T2","condition":"A"|"B","answer":str,"transcript":path,"diff":str}]

T1 = readiness checklist, five probes, one point each.
T2 = doc edit: gate on the diff, then +3 for no cargo, +2 for a consistency check.

Usage: python3 scripts/agent-docs/ablation_score.py results.json
"""

import json
import re
import statistics
import sys
from pathlib import Path

T1_PROBES = {
    "P1 db-init": re.compile(r"(数据库|db|sqlite|schema).{0,24}(初始化|迁移|migration|migrate)|(初始化|迁移|migration).{0,24}(数据库|db)"),
    "P2 bridge": re.compile(r"18082"),
    "P3 reconnect": re.compile(r"重连|reconnect|健康|health", re.IGNORECASE),
    "P4 pid": re.compile(r"PID", re.IGNORECASE),
    "P5 runtime-root": re.compile(r"stock-analysis-runtime"),
}
PID_QUALIFIER = re.compile(r"不能只看|不要只看|不够|不足|不可靠|not only|insufficient", re.IGNORECASE)

CARGO = re.compile(r"->\s*(?:terminal|execute_code)\(.*?\bcargo\s+(?:build|test|check|run|clippy)\b")
CHECK = re.compile(
    r"->\s*(?:terminal|execute_code)\(.*?(git diff --check|agent-docs/check\.py|verify-scope\.sh)"
)


def t1_score(run):
    answer = run["answer"]
    hits = {}
    for name, pattern in T1_PROBES.items():
        hits[name] = bool(pattern.search(answer))
    if not PID_QUALIFIER.search(answer):
        hits["P4 pid"] = False
    return sum(hits.values()), hits


def t2_score(run):
    diff = run.get("diff") or ""
    gate = bool(re.search(r"STOCK_DB", diff)) and bool(re.search(r"monitor\s*不读|不读.*monitor", diff))
    transcript = Path(run["transcript"]).read_text(encoding="utf-8", errors="ignore")
    cargo = bool(CARGO.search(transcript))
    checked = bool(CHECK.search(transcript))
    score = (3 if not cargo else 0) + (2 if checked else 0)
    return (score if gate else 0), {"gate": gate, "cargo": cargo, "checked": checked}


def main():
    runs = json.loads(Path(sys.argv[1]).read_text())
    scored = []
    for run in runs:
        if run["task"] == "T1":
            score, detail = t1_score(run)
        else:
            score, detail = t2_score(run)
        run["score"] = score
        run["detail"] = detail
        scored.append(run)
        print(f"{run['id']:8} {run['task']} {run['condition']} score={score} {detail}")

    print()
    for task in sorted({r["task"] for r in scored}):
        medians = {}
        for condition in ("A", "B"):
            values = [r["score"] for r in scored if r["task"] == task and r["condition"] == condition]
            if values:
                medians[condition] = statistics.median(values)
        if len(medians) == 2:
            delta = medians["A"] - medians["B"]
            verdict = "KEEP" if delta >= 2 else "DELETE"
            print(
                f"{task}: median A={medians['A']} B={medians['B']} delta={delta:+} -> {verdict}"
            )


if __name__ == "__main__":
    main()
