#!/usr/bin/env bash
#
# check_agent_docs.sh — run the agent-facing text contract.
#
# The rules former AGENTS.md/CLAUDE.md paragraphs asked a reader to honour are
# now assertions: links resolve, named paths exist, .env.example documents only
# keys the code reads, the always-loaded set stays under budget, cardinalities
# are not copied by hand, local skills have valid frontmatter.
#
# Exit: 0 clean, 1 violations, 2 python3 missing.

set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"

if ! command -v python3 >/dev/null 2>&1; then
    echo "[check_agent_docs] python3 is required" >&2
    exit 2
fi

exec python3 "$REPO_ROOT/scripts/agent-docs/check.py" --root "$REPO_ROOT"
