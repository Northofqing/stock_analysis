#!/usr/bin/env bash
# Derive the smallest sufficient verification set from the changed paths.
#
# This replaces the "按改动范围验证" checklist: the mapping lives in code so it
# cannot drift from the repo layout. It plans by default; --run executes.
#
#   scripts/verify-scope.sh              # print the plan
#   scripts/verify-scope.sh --run        # execute, stop at first failure
#   scripts/verify-scope.sh --base HEAD~1
#
# Scope is a floor, not a ceiling: it cannot see cross-module contracts,
# trading/risk/push behaviour, or runtime state. Say what you did not run.
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

BASE="HEAD"
RUN=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --run) RUN=1 ;;
        --base)
            [ "$#" -ge 2 ] || { echo "--base needs a revision" >&2; exit 2; }
            BASE="$2"; shift
            ;;
        -h|--help)
            sed -n '2,14p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *) echo "unknown arg: $1" >&2; exit 2 ;;
    esac
    shift
done

changed="$(
    {
        git diff --name-only "$BASE" --
        git ls-files --others --exclude-standard
    } | sed '/^$/d' | sort -u
)"

if [ -z "$changed" ]; then
    echo "no changes against $BASE; nothing to verify"
    exit 0
fi

plan=("git diff --check")
code=0
docs_check=0
src_changed=0
lib_changed=0
modules=()
test_targets=()
bins=()
selection_touched=0
cargo_manifest=0
ticket_pilot=0
push_caliber=0
broker_winrate=0
ticket_readiness=0
selection_inputs=0

while IFS= read -r path; do
    case "$path" in
        scripts/auction_selection_review.py|scripts/tdx_put_server.py|scripts/sync_tdx_lday.sh|\
        scripts/tests/test_auction_selection_review.py|scripts/tests/test_tdx_early_sync.py|\
        scripts/ticket_ops_check_cron.sh|src/bin/monitor/auction_selection.rs|\
        src/bin/monitor/winrate.rs|src/bin/monitor/winrate/*.rs) selection_inputs=1 ;;
    esac
    case "$path" in
        scripts/ticket_readiness.py|scripts/ticket_acceptance_check.py|scripts/ticket_acceptance_streak.py|\
        scripts/ticket_ops_check.py|scripts/tests/test_ticket_readiness.py|\
        src/bin/monitor/board_coverage.rs|src/bin/monitor/close_selection.rs|\
        src/bin/monitor/winrate/inputs.rs) ticket_readiness=1 ;;
    esac
    case "$path" in
        scripts/winrate_live.py|scripts/broker_ledger_reconcile.py|scripts/ticket_ops_check.py|\
        scripts/import_broker_fills.py|scripts/import_broker_snapshot.py|\
        scripts/tests/test_winrate_live.py|scripts/tests/test_broker_winrate.py|\
        src/bin/import_user_position_snapshot.rs|src/bin/import_user_account_summary.rs|\
        src/monitor/trade_ledger.rs) broker_winrate=1 ;;
    esac
    case "$path" in
        scripts/audit_push_tech_caliber.py|scripts/tests/test_audit_push_tech_caliber.py|\
        src/monitor/ticket_card.rs|src/monitor/ticket_auction_price.rs|\
        src/monitor/watch_pool_monitor.rs|src/monitor/ticket_entry_trigger.rs|\
        src/bin/monitor/push_templates.rs|\
        config/a_share_market_holidays.csv|scripts/reliability_common.py) push_caliber=1 ;;
    esac
    case "$path" in
        scripts/ticket_paper_pilot.py|scripts/tests/test_ticket_paper_pilot.py|\
        src/database/ticket_paper_intent.rs|src/database/decision_outcome.rs|\
        src/decision/ticket_paper_execution.rs|src/decision/intraday_monitor.rs|\
        src/monitor/ticket_entry_trigger.rs|src/broker/ticket.rs) ticket_pilot=1 ;;
    esac
    case "$path" in
        *.md|docs/*|AGENTS.md|CLAUDE.md) docs_check=1 ;;
        src/*)
            code=1; src_changed=1
            case "$path" in
                src/bin/*)
                    bin="${path#src/bin/}"; bin="${bin%%/*}"
                    bins+=("${bin%.rs}")
                    ;;
                src/lib.rs|src/main.rs) lib_changed=1 ;;
                *)
                    mod="${path#src/}"; mod="${mod%%/*}"; mod="${mod%.rs}"
                    modules+=("$mod")
                    ;;
            esac
            ;;
        tests/*.rs)
            code=1
            name="${path#tests/}"
            test_targets+=("${name%.rs}")
            ;;
        Cargo.toml|Cargo.lock|build.rs|.cargo/*)
            code=1; cargo_manifest=1
            ;;
        config/selection/*)
            selection_touched=1
            ;;
        config/*|contracts/*)
            ;;
        scripts/agent-docs/*|tools/compliance/*)
            docs_check=1
            ;;
    esac
done <<< "$changed"

case " ${modules[*]-} " in *" selection "*) selection_touched=1 ;; esac

if [ "$docs_check" -eq 1 ]; then
    plan+=("python3 scripts/agent-docs/check.py")
fi

if [ "$ticket_pilot" -eq 1 ]; then
    plan+=("python3 -B -m unittest scripts.tests.test_ticket_paper_pilot")
fi

if [ "$push_caliber" -eq 1 ]; then
    plan+=("python3 -B -m unittest scripts.tests.test_audit_push_tech_caliber")
fi

if [ "$broker_winrate" -eq 1 ]; then
    plan+=("python3 -B -m unittest scripts.tests.test_winrate_live scripts.tests.test_broker_winrate")
fi

if [ "$ticket_readiness" -eq 1 ]; then
    plan+=("python3 -B -m unittest scripts.tests.test_ticket_readiness")
fi

if [ "$selection_inputs" -eq 1 ]; then
    plan+=("bash -n scripts/sync_tdx_lday.sh" "bash -n scripts/ticket_ops_check_cron.sh")
    plan+=("python3 -B -m unittest scripts.tests.test_tdx_early_sync scripts.tests.test_auction_selection_review scripts.tests.test_auction_trade_review")
fi

if [ "$code" -eq 1 ]; then
    plan+=("cargo fmt --all -- --check")
fi

if [ "$cargo_manifest" -eq 1 ]; then
    plan+=("cargo check --locked --all-targets")
else
    for bin in $(printf '%s\n' "${bins[@]:-}" | sed '/^$/d' | sort -u); do
        plan+=("cargo test --bin $bin")
    done
    unique_modules="$(printf '%s\n' "${modules[@]:-}" | sed '/^$/d' | sort -u)"
    if [ -n "$unique_modules" ]; then
        count="$(printf '%s\n' "$unique_modules" | wc -l | tr -d ' ')"
        if [ "$count" -gt 3 ]; then
            plan+=("cargo test --lib")
        else
            for mod in $unique_modules; do
                plan+=("cargo test --lib $mod::")
            done
        fi
    elif [ "$lib_changed" -eq 1 ] || { [ "$src_changed" -eq 1 ] && [ "${#bins[@]}" -eq 0 ]; }; then
        plan+=("cargo check --lib")
    fi
    for target in $(printf '%s\n' "${test_targets[@]:-}" | sed '/^$/d' | sort -u); do
        plan+=("cargo test --test $target")
    done
fi

if [ "$selection_touched" -eq 1 ]; then
    echo "note: src/+config/ changes invalidate the selection activation (monitor" >&2
    echo "      fail-closes on hash mismatch); reissue before restart:" >&2
    echo "      ./target/release/selection_activation_prepare print-activation <reviewer> <future-rfc3339>" >&2
fi

echo "changed: $(grep -c . <<< "$changed") path(s) vs $BASE"
printf '  %s\n' "${plan[@]}"

if [ "$RUN" -eq 1 ]; then
    for cmd in "${plan[@]}"; do
        echo "==> $cmd"
        if ! bash -c "$cmd"; then
            echo "FAILED: $cmd" >&2
            exit 1
        fi
    done
    echo "scope verification passed"
fi
