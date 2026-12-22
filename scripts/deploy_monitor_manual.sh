#!/usr/bin/env bash
# Deploy monitor as a detached process: build -> verify build root -> stop the
# running instance -> install the binary -> start it in its own session.
#
# The LaunchAgent was disabled by user decision on 2026-12-09 (plist renamed
# `com.stockanalysis.monitor.plist.disabled-20261209-manual`). Do not reintroduce
# `nohup`: a session teardown kills its own process group, and nohup only blocks
# SIGHUP (2026-09-23: monitor died with the session, 46 minutes of downtime).
# The python launcher below double-forks and calls setsid(), so the process is in
# a new session and survives its caller. `tools/compliance/lib/check_no_nohup_monitor.sh`
# fails the gate on any regression.
set -euo pipefail

REPO_ROOT="${STOCK_ANALYSIS_REPO_ROOT:-/Users/zhangzhen/Desktop/Quant/stock_analysis}"
RUNTIME_ROOT="${STOCK_ANALYSIS_RUNTIME_ROOT:-/Users/zhangzhen/.local/share/stock-analysis-runtime}"
BUILD=1
PREFLIGHT=0
for arg in "$@"; do
    case "$arg" in
        --no-build) BUILD=0 ;;
        --preflight) PREFLIGHT=1 ;;
        -h|--help)
            echo "usage: $0 [--no-build] [--preflight]"
            echo "  build release monitor for $RUNTIME_ROOT, install it, then start it"
            echo "  detached from this shell (double-fork + setsid); pid in monitor.pid"
            exit 0
            ;;
        *)
            echo "unknown arg: $arg" >&2
            exit 2
            ;;
    esac
done

PIDFILE="$RUNTIME_ROOT/monitor.pid"
LOG="$RUNTIME_ROOT/logs/monitor-manual.log"
SOURCE="$REPO_ROOT/target/release/monitor"
DEST="$RUNTIME_ROOT/target/release/monitor"

mkdir -p "$RUNTIME_ROOT/logs" "$RUNTIME_ROOT/target/release"

if [ "$BUILD" -eq 1 ]; then
    echo "[deploy] building release monitor for $RUNTIME_ROOT ..."
    cd "$REPO_ROOT"
    STOCK_ANALYSIS_BUILD_PRODUCTION_ROOT="$RUNTIME_ROOT" \
        cargo build --release --bin monitor
fi

if [ ! -f "$SOURCE" ]; then
    echo "[deploy] missing binary: $SOURCE" >&2
    exit 1
fi

# IMPOSSIBLE.md 2026-12-05: a binary built without STOCK_ANALYSIS_BUILD_PRODUCTION_ROOT
# binds the repository root and silently uses the wrong database.
if ! grep -aqF -- "$RUNTIME_ROOT" "$SOURCE"; then
    echo "[deploy] binary does not embed $RUNTIME_ROOT; rebuild with" >&2
    echo "         STOCK_ANALYSIS_BUILD_PRODUCTION_ROOT=$RUNTIME_ROOT" >&2
    exit 1
fi

# The monitor invokes --early. An older shell script would silently run the
# full transfer even when the VM still has yesterday's files.
SYNC_SCRIPTS=(tdx_put_server.py sync_tdx_lday.sh)
STAMP="$(date +%Y%m%d-%H%M%S)"
mkdir -p "$RUNTIME_ROOT/scripts"
STAGE="$(mktemp -d "$RUNTIME_ROOT/scripts/.tdx-deploy.XXXXXX")"
trap 'rm -f "$STAGE/tdx_put_server.py" "$STAGE/sync_tdx_lday.sh"; rmdir "$STAGE"' EXIT
install -m 0644 "$REPO_ROOT/scripts/tdx_put_server.py" "$STAGE/tdx_put_server.py"
install -m 0755 "$REPO_ROOT/scripts/sync_tdx_lday.sh" "$STAGE/sync_tdx_lday.sh"
bash -n "$STAGE/sync_tdx_lday.sh"
python3 -c 'import ast, pathlib, sys; ast.parse(pathlib.Path(sys.argv[1]).read_bytes())' "$STAGE/tdx_put_server.py"
for name in "${SYNC_SCRIPTS[@]}"; do
    file="$RUNTIME_ROOT/scripts/$name"
    if [ -f "$file" ] && ! cmp -s "$STAGE/$name" "$file"; then
        cp -p "$file" "$file.pre-deploy-$STAMP"
    fi
done

find_runtime_pids() {
    if [ -f "$PIDFILE" ]; then
        local pid
        pid="$(tr -dc '0-9' < "$PIDFILE")"
        if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
            echo "$pid"
            return
        fi
    fi
    # First migration has no pidfile: accept a monitor whose cwd is the runtime root.
    local pid cwd
    for pid in $(pgrep -f 'target/release/monitor$' 2>/dev/null || true); do
        cwd="$(lsof -a -p "$pid" -d cwd -Fn 2>/dev/null | sed -n 's/^n//p' | head -1)"
        if [ "$cwd" = "$RUNTIME_ROOT" ]; then
            echo "$pid"
        fi
    done
}

PIDS="$(find_runtime_pids | sort -u)"
if [ -n "$PIDS" ]; then
    echo "[deploy] stopping monitor pid(s): $PIDS"
    for pid in $PIDS; do
        kill -TERM "$pid" 2>/dev/null || true
    done
    for _ in $(seq 1 20); do
        alive=0
        for pid in $PIDS; do
            if kill -0 "$pid" 2>/dev/null; then alive=1; fi
        done
        [ "$alive" -eq 0 ] && break
        sleep 0.5
    done
    for pid in $PIDS; do
        if kill -0 "$pid" 2>/dev/null; then
            echo "[deploy] monitor $pid did not stop after TERM" >&2
            exit 1
        fi
    done
else
    echo "[deploy] no running monitor found; starting a new one"
fi

if [ -f "$DEST" ]; then
    OLD_HASH="$(shasum -a 256 "$DEST" | awk '{print $1}')"
    cp -p "$DEST" "$DEST.pre-deploy-$STAMP"
    echo "[deploy] old binary: ${OLD_HASH:0:24} -> $DEST.pre-deploy-$STAMP"
fi
for name in "${SYNC_SCRIPTS[@]}"; do
    mv -f "$STAGE/$name" "$RUNTIME_ROOT/scripts/$name"
done
cp -f "$SOURCE" "$DEST"
chmod +x "$DEST"
NEW_HASH="$(shasum -a 256 "$DEST" | awk '{print $1}')"
echo "[deploy] installed: ${NEW_HASH:0:24}"

rm -f "$PIDFILE"
python3 - "$DEST" "$RUNTIME_ROOT" "$LOG" "$PIDFILE" <<'PY'
import os
import sys

binary, root, log_path, pidfile = sys.argv[1:5]

if os.fork() > 0:
    os._exit(0)
os.setsid()
if os.fork() > 0:
    os._exit(0)

os.chdir(root)
null = os.open(os.devnull, os.O_RDONLY)
log = os.open(log_path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o644)
os.dup2(null, 0)
os.dup2(log, 1)
os.dup2(log, 2)
with open(pidfile, "w") as handle:
    handle.write(str(os.getpid()))
os.execv(binary, [binary])
PY

sleep 2
if [ ! -s "$PIDFILE" ]; then
    echo "[deploy] no pid written; monitor failed to start" >&2
    exit 1
fi
NEW_PID="$(tr -dc '0-9' < "$PIDFILE")"
if ! kill -0 "$NEW_PID" 2>/dev/null; then
    echo "[deploy] monitor $NEW_PID exited immediately; see $LOG" >&2
    exit 1
fi
echo "[deploy] started pid=$NEW_PID cwd=$RUNTIME_ROOT session=detached"
echo "[deploy] readiness is not implied by the pid: wait for the database-init line,"
echo "[deploy] bridge 127.0.0.1:18082 listening, and the monitor reconnect record"
echo "[deploy] log: $LOG"

if [ "$PREFLIGHT" -eq 1 ]; then
    if [ -x "$REPO_ROOT/scripts/ticket_phase1_preflight.sh" ]; then
        echo "[deploy] running preflight ..."
        "$REPO_ROOT/scripts/ticket_phase1_preflight.sh" || true
    else
        echo "[deploy] --preflight skipped: scripts/ticket_phase1_preflight.sh is absent"
    fi
fi
