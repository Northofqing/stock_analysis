#!/usr/bin/env bash
#
# check_no_nohup_monitor.sh — a live script must not start the monitor itself.
#
# Why: the invoking session kills its own process group on exit. `nohup` only
# blocks SIGHUP, so a nohup-started monitor dies with the session and leaves no
# crash report (2026-09-23: silent for 46 minutes). scripts/deploy_monitor_manual.sh
# double-forks and calls setsid() so the process is in its own session.
#
# Scope: scripts/, tools/, deploy/ and root *.sh. Files whose name carries a
# yyyymmdd stamp are dated incident records, not executable deployment paths,
# and are skipped.
#
# Exit: 0 clean, 1 violation.

set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"

violations=0
while IFS= read -r file; do
    case "$(basename "$file")" in
        *_20[0-9][0-9][0-9][0-9][0-9][0-9]*|*_20[0-9][0-9][0-9][0-9][0-9][0-9]_*) continue ;;
    esac
    while IFS=: read -r lineno line; do
        stripped="${line#"${line%%[![:space:]]*}"}"
        case "$stripped" in \#*) continue ;; esac
        # Messages about nohup are not uses of nohup.
        case "$stripped" in echo*|printf*|warn*|say*) continue ;; esac
        case "$line" in *nohup*) ;; *) continue ;; esac
        # Require the word `nohup` followed by whitespace: `check_no_nohup_monitor`
        # is a name, not an invocation.
        printf '%s' "$line" | grep -Eq '(^|[[:space:]])nohup[[:space:]]+[^[:space:]]' || continue
        case "$line" in *monitor*|*grpc_market_server*) ;; *) continue ;; esac
        echo "[check_no_nohup_monitor] ${file#"$REPO_ROOT"/}:$lineno starts a service with nohup" >&2
        echo "    $stripped" >&2
        violations=$((violations + 1))
    done < <(grep -nE 'nohup' "$file" 2>/dev/null || true)
done < <(find "$REPO_ROOT/scripts" "$REPO_ROOT/tools" "$REPO_ROOT/deploy" \
              -type f -name '*.sh' 2>/dev/null; \
         find "$REPO_ROOT" -maxdepth 1 -type f -name '*.sh' 2>/dev/null)

if [ "$violations" -ne 0 ]; then
    echo "[check_no_nohup_monitor] $violations violation(s): use scripts/deploy_monitor_manual.sh (double-fork + setsid)" >&2
    exit 1
fi
echo "[check_no_nohup_monitor] clean"
exit 0
