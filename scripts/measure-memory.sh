#!/bin/bash
# Measures koma's M1 gates, in three parts:
#
#   1. latency: cold `koma --capture --headless` (no sampling, which would
#      distort it) from process start to `overlay interactive`;
#   2. memory: the resident agent idle, one capture helper's peak footprint,
#      and the agent again after the helper exits;
#   3. lifecycle: the helper exits 0 after copying, and the agent keeps
#      nothing.
#
#   scripts/measure-memory.sh [path/to/koma]
#
# Environment:
#   KOMA_LATENCY_MAX_MS  (default 200)  overlay-ready deadline
#   KOMA_CAPTURE_MAX_MIB (default 64)   capture helper peak footprint gate
#
# The capture peak depends on the display's pixel count: one frozen frame is
# W×H×4 bytes (3600×2338 ≈ 32 MiB here). 64 MiB is the M1 gate for the
# built-in Retina display; a 5K/6K panel should be judged with its own
# single-frame size in mind.
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${1:-${KOMA_BIN:-$ROOT/target/release/koma}}"
LOG_DIR="${TMPDIR:-/tmp}/koma-memory"
mkdir -p "$LOG_DIR"
LAT_LOG="$LOG_DIR/latency.log"
AGENT_LOG="$LOG_DIR/agent.log"
HELPER_LOG="$LOG_DIR/helper.log"
LAT_MAX_MS="${KOMA_LATENCY_MAX_MS:-200}"
PEAK_MAX_MIB="${KOMA_CAPTURE_MAX_MIB:-64}"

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

echo "== koma M1 memory & latency =="
echo "binary: $BIN ($(stat -f '%z' "$BIN" | awk '{printf "%.1f", $1/1048576}') MiB)"
echo

# --- 1. Latency (no footprint sampling while it runs) ---------------------
# Three cold helpers; the median is the gate (one system hiccup should not
# decide it). Sampling `footprint` here would inflate the numbers, so this
# pass does not sample at all.
LATS=""
PRES=""
for i in 1 2 3; do
    RUST_LOG=info "$BIN" --capture --headless >"$LAT_LOG" 2>&1
    LAT_STATUS=$?
    if [ "$LAT_STATUS" -ne 0 ]; then
        echo "FAIL: latency helper $i exited $LAT_STATUS; log:" >&2
        cat "$LAT_LOG" >&2
        exit 2
    fi
    LAT=$(grep -o 'overlay interactive in [0-9]* ms' "$LAT_LOG" | grep -o '[0-9]*' | head -1)
    PRE=$(grep -o 'precapture finished in [0-9]* ms' "$LAT_LOG" | grep -o '[0-9]*' | head -1)
    if [ -z "$LAT" ]; then
        echo "FAIL: the helper never reported an interactive overlay; log:" >&2
        cat "$LAT_LOG" >&2
        exit 2
    fi
    LATS="$LATS $LAT"
    PRES="$PRES ${PRE:-0}"
done
LAT_MS=$(printf '%s\n' $LATS | sort -n | sed -n '2p')
PRE_MS=$(printf '%s\n' $PRES | sort -n | sed -n '2p')
LAT_MIN=$(printf '%s\n' $LATS | sort -n | head -1)
LAT_MAX=$(printf '%s\n' $LATS | sort -n | tail -1)
echo "capture latency:  overlay ${LAT_MIN}/${LAT_MS}/${LAT_MAX} ms (min/median/max); SCK precapture median ${PRE_MS} ms"

# --- 2. Agent idle --------------------------------------------------------
RUST_LOG=info "$BIN" >"$AGENT_LOG" 2>&1 &
AGENT_PID=$!
sleep 5

AGENT_IDLE=$(footprint_bytes "$AGENT_PID")
AGENT_RSS=$(rss_kib "$AGENT_PID")
if [ -z "$AGENT_IDLE" ]; then
    echo "FAIL: the agent did not start; log:" >&2
    cat "$AGENT_LOG" >&2
    exit 2
fi
echo "agent idle:       footprint $(mib "$AGENT_IDLE") MiB   RSS $((AGENT_RSS / 1024)) MiB"

# --- 3. Capture helper peak ----------------------------------------------
RUST_LOG=info "$BIN" --capture --headless >"$HELPER_LOG" 2>&1 &
HELPER_PID=$!
HELPER_PEAK=0
while kill -0 "$HELPER_PID" 2>/dev/null; do
    BYTES=$(footprint_bytes "$HELPER_PID")
    if [ -n "$BYTES" ] && [ "$BYTES" -gt "$HELPER_PEAK" ]; then
        HELPER_PEAK=$BYTES
    fi
    sleep 0.1
done
wait "$HELPER_PID"
HELPER_STATUS=$?
HELPER_PID=
if [ "$HELPER_STATUS" -ne 0 ]; then
    echo "FAIL: capture helper exited $HELPER_STATUS; log:" >&2
    cat "$HELPER_LOG" >&2
    exit 2
fi
echo "capture peak:     footprint $(mib "$HELPER_PEAK") MiB   (exited 0)"

sleep 1
AGENT_AFTER=$(footprint_bytes "$AGENT_PID")
AGENT_RSS_AFTER=$(rss_kib "$AGENT_PID")
echo "agent after:      footprint $(mib "$AGENT_AFTER") MiB   RSS $((AGENT_RSS_AFTER / 1024)) MiB"

KEPT=$((AGENT_AFTER - AGENT_IDLE))
echo "kept by agent:    $(mib "$KEPT") MiB"
echo

# --- 4. Gates -------------------------------------------------------------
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
if [ "$LAT_MS" -gt "$LAT_MAX_MS" ]; then
    echo "FAIL: median overlay ready in ${LAT_MS} ms, above ${LAT_MAX_MS} ms"
    status=1
fi
PEAK_LIMIT=$((PEAK_MAX_MIB * 1048576))
if [ "$HELPER_PEAK" -gt "$PEAK_LIMIT" ]; then
    echo "FAIL: capture peak $(mib "$HELPER_PEAK") MiB, above ${PEAK_MAX_MIB} MiB"
    status=1
fi
if ! grep -q "capture: copied .* px to the clipboard" "$HELPER_LOG"; then
    echo "FAIL: the helper did not copy the selection"
    status=1
fi
if ! grep -q "capture: quitting" "$HELPER_LOG"; then
    echo "FAIL: the helper did not reach its quit path"
    status=1
fi
if [ "$status" -eq 0 ]; then
    echo "PASS: overlay ${LAT_MS} ms, capture ≤ ${PEAK_MAX_MIB} MiB, resident ≤ 15 MiB, no residue"
fi
exit "$status"
