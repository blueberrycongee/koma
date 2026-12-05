#!/bin/bash
# The interactive hot-path gate: 200 paced (120 Hz) synthetic events per
# phase through the real overlay, then the live pin's drag/zoom path.
#
#   scripts/perf-probe.sh [path/to/koma]
#
# Each phase must stay under the 8.3 ms frame budget; medians are expected
# below 1 ms. The capture probe uses a synthetic frame so it needs no TCC
# grant. Exit status is non-zero when a gate fails or a helper crashes.
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${1:-${KOMA_BIN:-$ROOT/target/release/koma}}"
LOG_DIR="${TMPDIR:-/tmp}/koma-perf"
mkdir -p "$LOG_DIR"
CAPTURE_LOG="$LOG_DIR/capture.log"
SEED_LOG="$LOG_DIR/seed.log"
PIN_LOG="$LOG_DIR/pin.log"

if [ ! -x "$BIN" ]; then
    echo "missing $BIN (cargo build --release first)" >&2
    exit 2
fi

pkill -x koma 2>/dev/null
sleep 0.5

echo "== capture hot path =="
RUST_LOG=info "$BIN" --capture --headless --synthetic --perf-probe >"$CAPTURE_LOG" 2>&1
CAPTURE_STATUS=$?
grep 'perf:' "$CAPTURE_LOG" || true
if [ "$CAPTURE_STATUS" -ne 0 ] || ! grep -q 'perf: PASS' "$CAPTURE_LOG"; then
    echo "FAIL: capture perf probe exited $CAPTURE_STATUS" >&2
    tail -20 "$CAPTURE_LOG" >&2
    exit 2
fi

echo
echo "== pin hot path =="
RUST_LOG=info "$BIN" --capture --headless --synthetic --annotate >"$SEED_LOG" 2>&1
SEED=$(grep -o 'selftest image .* at .*' "$SEED_LOG" | tail -1 | sed 's/.* at //')
if [ -z "$SEED" ] || [ ! -f "$SEED" ]; then
    echo "FAIL: the annotated seed was not written" >&2
    tail -20 "$SEED_LOG" >&2
    exit 2
fi
cp "$SEED" "$LOG_DIR/pin-seed.png"
KOMA_PIN_PERF=1 RUST_LOG=info "$BIN" --pin "$LOG_DIR/pin-seed.png" \
    --x 300 --y 200 --w 480 --h 240 >"$PIN_LOG" 2>&1
PIN_STATUS=$?
grep 'pin perf:' "$PIN_LOG" || true
if [ "$PIN_STATUS" -ne 0 ] || ! grep -q 'pin perf: PASS' "$PIN_LOG"; then
    echo "FAIL: pin perf probe exited $PIN_STATUS" >&2
    tail -20 "$PIN_LOG" >&2
    exit 2
fi

echo
echo "PASS: capture and pin hot paths are inside the 120 Hz frame budget"
