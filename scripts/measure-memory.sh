#!/bin/bash
# Measures koma's M0 memory: the resident agent, one panel helper, and the
# agent again after the helper exits. See docs/architecture.md.
#
#   scripts/measure-memory.sh [path/to/koma]
#
# Fails (exit 1) when the agent is above 15 MiB, when the agent keeps more
# than 0.5 MiB after the helper exits, or when the helper does not exit 0.
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${1:-$ROOT/target/release/koma}"
LOG_DIR="${TMPDIR:-/tmp}/koma-memory"
mkdir -p "$LOG_DIR"
AGENT_LOG="$LOG_DIR/agent.log"
HELPER_LOG="$LOG_DIR/helper.log"

if [ ! -x "$BIN" ]; then
    echo "missing $BIN (cargo build --release first)" >&2
    exit 2
fi

footprint_bytes() {
    /usr/bin/footprint --pid "$1" -f bytes 2>/dev/null |
        awk '/phys_footprint:/ { print $2; exit }'
}

mib() {
    awk -v b="$1" 'BEGIN { printf "%.2f", b / 1048576 }'
}

rss_kib() {
    ps -p "$1" -o rss= 2>/dev/null | tr -d ' '
}

cleanup() {
    [ -n "${HELPER_PID:-}" ] && kill "$HELPER_PID" 2>/dev/null
    [ -n "${AGENT_PID:-}" ] && kill "$AGENT_PID" 2>/dev/null
}
trap cleanup EXIT

# A leftover koma would hold the hot key and confuse the numbers.
pkill -x koma 2>/dev/null
sleep 0.5

echo "== koma M0 memory =="
echo "binary: $BIN ($(stat -f '%z' "$BIN" | awk '{printf "%.1f", $1/1048576}') MiB)"
echo

RUST_LOG=info "$BIN" >"$AGENT_LOG" 2>&1 &
AGENT_PID=$!
sleep 5

AGENT_IDLE=$(footprint_bytes "$AGENT_PID")
AGENT_RSS=$(rss_kib "$AGENT_PID")
if [ -z "$AGENT_IDLE" ]; then
    echo "the agent did not start; log:" >&2
    cat "$AGENT_LOG" >&2
    exit 2
fi
echo "agent idle:       footprint $(mib "$AGENT_IDLE") MiB   RSS $((AGENT_RSS / 1024)) MiB"

# One helper, which opens the M0 panel and closes it itself after 2.5 s.
RUST_LOG=info "$BIN" --m0-panel --selftest >"$HELPER_LOG" 2>&1 &
HELPER_PID=$!
HELPER_PEAK=0
while kill -0 "$HELPER_PID" 2>/dev/null; do
    BYTES=$(footprint_bytes "$HELPER_PID")
    if [ -n "$BYTES" ] && [ "$BYTES" -gt "$HELPER_PEAK" ]; then
        HELPER_PEAK=$BYTES
    fi
    sleep 0.2
done
wait "$HELPER_PID"
HELPER_STATUS=$?
HELPER_PID=
if [ "$HELPER_STATUS" -ne 0 ]; then
    echo "helper exited $HELPER_STATUS; log:" >&2
    cat "$HELPER_LOG" >&2
    exit 2
fi
echo "helper peak:      footprint $(mib "$HELPER_PEAK") MiB   (exited 0)"

sleep 1
AGENT_AFTER=$(footprint_bytes "$AGENT_PID")
AGENT_RSS_AFTER=$(rss_kib "$AGENT_PID")
echo "agent after:      footprint $(mib "$AGENT_AFTER") MiB   RSS $((AGENT_RSS_AFTER / 1024)) MiB"

KEPT=$((AGENT_AFTER - AGENT_IDLE))
echo "kept by agent:    $(mib "$KEPT") MiB"
echo

status=0
# 15 MiB = 15728640 bytes.
if [ "$AGENT_IDLE" -gt 15728640 ]; then
    echo "FAIL: the agent is above 15 MiB"
    status=1
fi
if [ "$KEPT" -gt 524288 ]; then
    echo "FAIL: the agent kept more than 0.5 MiB after the helper exited"
    status=1
fi
if ! grep -q "probe #1 dropped" "$HELPER_LOG"; then
    echo "FAIL: the helper's native probe was not dropped"
    status=1
fi
if ! grep -q "helper: quitting after its panel closed" "$HELPER_LOG"; then
    echo "FAIL: the helper did not quit after closing its panel"
    status=1
fi
if [ "$status" -eq 0 ]; then
    echo "PASS: resident <= 15 MiB, helper exits, no residue in the agent"
fi
exit "$status"
