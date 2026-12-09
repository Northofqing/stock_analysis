#!/usr/bin/env bash
# 快速部署 monitor：构建 -> 停旧手工进程 -> 备份旧 binary -> 启动新手工进程。
#
# 这是 launchd 之外的显式替代流程。运行目录必须是 runtime root：
# .env、data/、logs/ 都以 cwd 为基准；不要把 cwd 设成编译目录。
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
            echo "  default: cargo build --release --bin monitor, then restart manual process"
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
    echo "[deploy] building release monitor ..."
    cd "$REPO_ROOT"
    STOCK_ANALYSIS_BUILD_PRODUCTION_ROOT="$RUNTIME_ROOT" \
        cargo build --release --bin monitor
fi

if [ ! -f "$SOURCE" ]; then
    echo "[deploy] missing binary: $SOURCE" >&2
    exit 1
fi

find_runtime_pids() {
    if [ -f "$PIDFILE" ]; then
        local pid
        pid="$(tr -dc '0-9' < "$PIDFILE")"
        if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
            echo "$pid"
            return
        fi
    fi
    # 首次迁移没有 pidfile：只接受 cwd 正好是运行根的 monitor。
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

STAMP="$(date +%Y%m%d-%H%M%S)"
if [ -f "$DEST" ]; then
    OLD_HASH="$(shasum -a 256 "$DEST" | awk '{print $1}')"
    cp -p "$DEST" "$DEST.pre-deploy-$STAMP"
    echo "[deploy] old binary: ${OLD_HASH:0:24} -> $DEST.pre-deploy-$STAMP"
fi
cp -f "$SOURCE" "$DEST"
chmod +x "$DEST"
NEW_HASH="$(shasum -a 256 "$DEST" | awk '{print $1}')"
echo "[deploy] new binary: ${NEW_HASH:0:24}"

cd "$RUNTIME_ROOT"
nohup ./target/release/monitor >> "$LOG" 2>&1 &
NEW_PID=$!
echo "$NEW_PID" > "$PIDFILE"
sleep 2
if ! kill -0 "$NEW_PID" 2>/dev/null; then
    echo "[deploy] monitor failed to stay alive; see $LOG" >&2
    exit 1
fi
echo "[deploy] started pid=$NEW_PID cwd=$RUNTIME_ROOT"

if [ "$PREFLIGHT" -eq 1 ]; then
    echo "[deploy] running preflight ..."
    "$REPO_ROOT/scripts/ticket_phase1_preflight.sh" || true
fi
