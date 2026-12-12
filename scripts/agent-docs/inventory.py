#!/usr/bin/env python3
"""Inventory agent-facing text: bytes, hash, and load bucket.

Reproducible evidence for the agent-text audit. Buckets answer one question:
does this file ever enter an agent's context, and if so, when?

  always      auto-loaded at session start (AGENTS.md, CLAUDE.md)
  entry       first file a human/agent reads (README.md)
  ondemand    read only when a task points at it (specs, ADRs, handoffs)
  history     dated records: plans, archives, per-version snapshots
  output      generated reports, not instructions
  skill       local agent tooling (untracked, not repo content)

Usage: python3 scripts/agent-docs/inventory.py [--json PATH]
"""

import argparse
import hashlib
import json
import os
from pathlib import Path

ALWAYS = ["AGENTS.md", "CLAUDE.md"]
ENTRY = ["README.md", "IMPOSSIBLE.md"]
ONDEMAND_PREFIXES = ("docs/",)
OUTPUT_PREFIXES = ("reports/", "backups/", "logs/")
HISTORY_PREFIXES = ("docs/_archive/", "docs/superpowers/", "docs/v9.", "docs/v10/",
                    "docs/v11/", "docs/v12/", "docs/v13/", "docs/v14.", "docs/v15.",
                    "docs/v16.", "docs/v17.", "docs/v18.", "docs/v19.")
SKILL_PREFIXES = (".agents/skills/", ".claude/skills/", ".cursor/skills/")
SKIP_DIRS = {"target", "vendor", "node_modules", ".git", ".worktrees", "client-bundle",
             ".codegraph", ".trellis", ".superpowers", ".planning", "data"}


def bucket_for(rel: str) -> str:
    if rel in ALWAYS:
        return "always"
    if rel in ENTRY:
        return "entry"
    if rel.startswith(SKILL_PREFIXES):
        return "skill"
    if rel.startswith(OUTPUT_PREFIXES):
        return "output"
    if rel.startswith(HISTORY_PREFIXES):
        return "history"
    if rel.startswith(ONDEMAND_PREFIXES) or rel.endswith(".md"):
        return "ondemand"
    return "other"


def collect(root: Path):
    rows = []
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = sorted(d for d in dirnames if d not in SKIP_DIRS)
        for name in filenames:
            if not name.lower().endswith((".md", ".mdc")):
                continue
            path = Path(dirpath) / name
            rel = path.relative_to(root).as_posix()
            data = path.read_bytes()
            rows.append({
                "path": rel,
                "bytes": len(data),
                "sha256": hashlib.sha256(data).hexdigest(),
                "bucket": bucket_for(rel),
            })
    return sorted(rows, key=lambda r: (-r["bytes"], r["path"]))


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[2])
    parser.add_argument("--json", type=Path)
    args = parser.parse_args()

    rows = collect(args.root)
    totals = {}
    for row in rows:
        agg = totals.setdefault(row["bucket"], {"files": 0, "bytes": 0})
        agg["files"] += 1
        agg["bytes"] += row["bytes"]

    print(f"{'bucket':10} {'files':>6} {'bytes':>10}")
    for bucket, agg in sorted(totals.items(), key=lambda kv: -kv[1]["bytes"]):
        print(f"{bucket:10} {agg['files']:6d} {agg['bytes']:10d}")
    always = sum(r["bytes"] for r in rows if r["bucket"] == "always")
    print(f"\nalways-loaded bytes: {always}")

    if args.json:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(json.dumps({"totals": totals, "files": rows},
                                        ensure_ascii=False, indent=2) + "\n")
        print(f"wrote {args.json}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
