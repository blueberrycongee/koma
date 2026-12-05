#!/bin/bash
# Measures koma's gates, in five parts:
#
#   1. latency: cold `koma-helper --capture --headless` (no sampling, which
#      would distort it) from process start to `overlay interactive`;
#   2. memory: the resident agent idle, one capture helper's peak footprint
#      (with the M2 annotations drawn and composited), and the agent again
#      after the helper exits;
#   3. annotations: the selftest writes the annotated selection, and the
#      capture reports the shape count and the composed pixel size;
#   4. pin: `koma --pin <png>` resident footprint, then its exit and the
#      agent's return to baseline;
#   5. OCR: `koma-helper --ocr <png> --selftest` latency/peak footprint and
#      the agent's return to baseline;
#   6. scroll: `koma-helper --scroll --selftest` stitches a synthetic long
#      page end to end (no TCC) and exits; peak footprint + no residue;
#   7. settings: `koma-helper --settings --selftest` opens the panel,
#      round-trips the config and closes itself; peak footprint + no residue.
#
#   scripts/measure-memory.sh [path/to/koma]
#
# The launcher and the helper are two Mach-O files in the same directory
# (`koma` and `koma-helper`), so passing the launcher path is enough; set
# KOMA_HELPER to override. The launcher is measured idle, the helper for
# capture/pin/OCR peaks.
#
# Environment:
#   KOMA_LATENCY_MAX_MS  (default 200)   overlay-ready deadline
#   KOMA_CAPTURE_MAX_MIB (default 96)    capture helper peak (annotated) gate
#   KOMA_PIN_MAX_MIB     (default 24)    one pin's resident footprint gate
#   KOMA_OCR_MAX_MS      (default 3000)  Vision recognition deadline (warm)
#   KOMA_OCR_MAX_MIB     (default 256)   OCR helper peak footprint gate
#   KOMA_SCROLL_MAX_MIB  (default 256)   scroll helper peak footprint gate
#   KOMA_SETTINGS_MAX_MIB(default 192)   settings helper peak footprint gate
#
# The capture peak depends on the display's pixel count: one frozen frame is
# W×H×4 bytes (3600×2338 ≈ 32 MiB here), plus the composed bitmap for the
# copy (another 32 MiB at this selection size). A 5K/6K panel should be
# judged with its own single-frame size in mind.
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${1:-${KOMA_BIN:-$ROOT/target/release/koma}}"
HELPER="${KOMA_HELPER:-$(dirname "$BIN")/koma-helper}"
LOG_DIR="${TMPDIR:-/tmp}/koma-memory"
mkdir -p "$LOG_DIR"
LAT_LOG="$LOG_DIR/latency.log"
AGENT_LOG="$LOG_DIR/agent.log"
HELPER_LOG="$LOG_DIR/helper.log"
PIN_LOG="$LOG_DIR/pin.log"
OCR_LOG="$LOG_DIR/ocr.log"
SCROLL_LOG="$LOG_DIR/scroll.log"
SETTINGS_LOG="$LOG_DIR/settings.log"
LAT_MAX_MS="${KOMA_LATENCY_MAX_MS:-200}"
PEAK_MAX_MIB="${KOMA_CAPTURE_MAX_MIB:-96}"
PIN_MAX_MIB="${KOMA_PIN_MAX_MIB:-24}"
OCR_MAX_MS="${KOMA_OCR_MAX_MS:-3000}"
OCR_MAX_MIB="${KOMA_OCR_MAX_MIB:-256}"
SCROLL_MAX_MIB="${KOMA_SCROLL_MAX_MIB:-256}"
SETTINGS_MAX_MIB="${KOMA_SETTINGS_MAX_MIB:-192}"

if [ ! -x "$BIN" ]; then
    echo "missing $BIN (cargo build --release --bins first)" >&2
    exit 2
fi
if [ ! -x "$HELPER" ]; then
    echo "missing $HELPER (cargo build --release --bins first; or set KOMA_HELPER)" >&2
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

# The largest footprint a process reaches while it runs.
peak_footprint() {
    local pid=$1 peak=0 bytes
    while kill -0 "$pid" 2>/dev/null; do
        bytes=$(footprint_bytes "$pid")
        if [ -n "$bytes" ] && [ "$bytes" -gt "$peak" ]; then
            peak=$bytes
        fi
        sleep 0.1
    done
    echo "$peak"
}

cleanup() {
    [ -n "${HELPER_PID:-}" ] && kill "$HELPER_PID" 2>/dev/null
    [ -n "${PIN_PID:-}" ] && kill "$PIN_PID" 2>/dev/null
    [ -n "${SCROLL_PID:-}" ] && kill "$SCROLL_PID" 2>/dev/null
    [ -n "${SETTINGS_PID:-}" ] && kill "$SETTINGS_PID" 2>/dev/null
    [ -n "${AGENT_PID:-}" ] && kill "$AGENT_PID" 2>/dev/null
}
trap cleanup EXIT

# A leftover koma would hold the hot key and confuse the numbers. Match the
# exact launcher path so another checkout's agent is not touched.
pkill -f "$BIN" 2>/dev/null
sleep 0.5

echo "== koma memory & latency =="
echo "launcher: $BIN ($(stat -f '%z' "$BIN" | awk '{printf "%.2f", $1/1048576}') MiB)"
echo "helper:   $HELPER ($(stat -f '%z' "$HELPER" | awk '{printf "%.2f", $1/1048576}') MiB)"
echo

# --- 1. Latency (no footprint sampling while it runs) ---------------------
# Three cold helpers; the median is the gate (one system hiccup should not
# decide it). Sampling `footprint` here would inflate the numbers, so this
# pass does not sample at all.
LATS=""
PRES=""
for i in 1 2 3; do
    RUST_LOG=info "$HELPER" --capture --headless >"$LAT_LOG" 2>&1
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

# --- 3. Capture helper peak, with every annotation drawn ------------------
RUST_LOG=info "$HELPER" --capture --headless --annotate >"$HELPER_LOG" 2>&1 &
HELPER_PID=$!
HELPER_PEAK=$(peak_footprint "$HELPER_PID")
wait "$HELPER_PID"
HELPER_STATUS=$?
HELPER_PID=
if [ "$HELPER_STATUS" -ne 0 ]; then
    echo "FAIL: capture helper exited $HELPER_STATUS; log:" >&2
    cat "$HELPER_LOG" >&2
    exit 2
fi
SHAPES=$(grep -o 'selftest annotations added ([0-9]* shapes)' "$HELPER_LOG" | grep -o '[0-9]*' | head -1)
SEED=$(grep -o 'selftest image [0-9]*x[0-9]* px' "$HELPER_LOG" | tail -1)
echo "capture peak:     footprint $(mib "$HELPER_PEAK") MiB   (exited 0, ${SEED:-no seed image})"

sleep 1
AGENT_AFTER=$(footprint_bytes "$AGENT_PID")
AGENT_RSS_AFTER=$(rss_kib "$AGENT_PID")
echo "agent after:      footprint $(mib "$AGENT_AFTER") MiB   RSS $((AGENT_RSS_AFTER / 1024)) MiB"

KEPT=$((AGENT_AFTER - AGENT_IDLE))
echo "kept by agent:    $(mib "$KEPT") MiB"
echo

# --- 4. Pin: one resident floating screenshot ----------------------------
SEED_PNG=$(grep -o 'selftest image .* at .*' "$HELPER_LOG" | tail -1 | sed 's/.* at //')
if [ -n "$SEED_PNG" ] && [ -f "$SEED_PNG" ]; then
    cp "$SEED_PNG" "$LOG_DIR/pin-seed.png"
else
    # Fall back to the temp-path helper so the pin gate still runs.
    RUST_LOG=info "$HELPER" --capture --headless >"$LOG_DIR/temp.log" 2>&1
    SEED_PNG=""
    echo "WARN: no annotated seed image; falling back to the clipboard-only helper" >&2
fi
PIN_PEAK=0
PIN_STEADY=0
if [ -f "$LOG_DIR/pin-seed.png" ]; then
    # The pin and the OCR helper both delete their hand-off file: keep a
    # pristine copy for each run.
    cp "$LOG_DIR/pin-seed.png" "$LOG_DIR/ocr-seed-orig.png"
    RUST_LOG=info "$HELPER" --pin "$LOG_DIR/pin-seed.png" \
        --x 300 --y 200 --w 480 --h 240 --autoclose 2200 >"$PIN_LOG" 2>&1 &
    PIN_PID=$!
    # Startup peak (decode + normalize + the first CA commit), then the
    # steady footprint of a pin that is simply on screen.
    sleep 1.2
    PIN_STEADY=$(footprint_bytes "$PIN_PID")
    PIN_PEAK=$(peak_footprint "$PIN_PID")
    wait "$PIN_PID"
    PIN_STATUS=$?
    PIN_PID=
    PIN_READY=$(grep -o 'ready in [0-9]* ms' "$PIN_LOG" | grep -o '[0-9]*' | head -1)
    if [ "$PIN_STATUS" -ne 0 ]; then
        echo "FAIL: pin exited $PIN_STATUS; log:" >&2
        cat "$PIN_LOG" >&2
        exit 2
    fi
    echo "pin resident:     footprint $(mib "$PIN_STEADY") MiB steady, $(mib "$PIN_PEAK") MiB peak   (ready in ${PIN_READY:-?} ms, exited 0)"
    sleep 0.6
    AGENT_PIN=$(footprint_bytes "$AGENT_PID")
    echo "agent after pin:  footprint $(mib "$AGENT_PIN") MiB"
else
    echo "FAIL: the pin gate had no image to pin" >&2
    PIN_STATUS=1
fi

# --- 5. OCR: Vision on a rendered screenshot -----------------------------
OCR_SEED="$LOG_DIR/ocr-seed.png"
OCR_PEAK=0
OCR_MS=0
OCR_FAILED=0
if [ -f "$LOG_DIR/ocr-seed-orig.png" ]; then
    # The first Vision call after a build pays a one-time model compile
    # (~20-30 s on this machine) that the ML compiler caches for the app's
    # signature; a released, stably signed build pays it once, on the first
    # screenshot. The helper's wire timeout is 30 s, so a slower compile can
    # end the first process before the cache is flushed. Warm twice: the
    # second call finishes the compile, the measured call is then warm.
    COLD_START=?
    for warm in 1 2; do
        cp "$LOG_DIR/ocr-seed-orig.png" "$OCR_SEED"
        COLD_START=$( { time -p "$HELPER" --ocr "$OCR_SEED" --selftest >/dev/null 2>&1; } 2>&1 | awk '/^real/ {printf "%.1f", $2 * 1000}')
    done
    cp "$LOG_DIR/ocr-seed-orig.png" "$OCR_SEED"
    RUST_LOG=info "$HELPER" --ocr "$OCR_SEED" --selftest >"$OCR_LOG" 2>&1 &
    OCR_PID=$!
    OCR_PEAK=$(peak_footprint "$OCR_PID")
    wait "$OCR_PID"
    OCR_STATUS=$?
    OCR_PID=
    OCR_MS=$(grep -o 'Vision [0-9]* ms' "$OCR_LOG" | grep -o '[0-9]*' | head -1)
    OCR_MS=${OCR_MS:-0}
    if [ "$OCR_STATUS" -ne 0 ]; then
        echo "FAIL: OCR helper exited $OCR_STATUS; log:" >&2
        cat "$OCR_LOG" >&2
        OCR_FAILED=1
    fi
    OCR_WHEN=$(grep -o 'helper ready in [0-9]* ms' "$OCR_LOG" | grep -o '[0-9]*' | head -1)
    echo "ocr helper:       Vision ${OCR_MS} ms (ready in ${OCR_WHEN:-?} ms), footprint $(mib "$OCR_PEAK") MiB (exited $OCR_STATUS)"
    echo "ocr cold start:   ${COLD_START:-?} ms for the first Vision call in this build (one-time model compile)"
    sleep 0.6
    AGENT_OCR=$(footprint_bytes "$AGENT_PID")
    echo "agent after ocr:  footprint $(mib "$AGENT_OCR") MiB"
else
    echo "FAIL: the OCR gate had no image" >&2
    OCR_FAILED=1
fi

# --- 6. Scroll: synthetic long page, stitched and encoded -----------------
SCROLL_PEAK=0
SCROLL_STATUS=1
SCROLL_LINE=""
RUST_LOG=info "$HELPER" --scroll --selftest >"$SCROLL_LOG" 2>&1 &
SCROLL_PID=$!
SCROLL_PEAK=$(peak_footprint "$SCROLL_PID")
wait "$SCROLL_PID"
SCROLL_STATUS=$?
SCROLL_PID=
SCROLL_LINE=$(grep -o 'scroll-selftest: PASS.*' "$SCROLL_LOG" | tail -1)
if [ "$SCROLL_STATUS" -eq 0 ] && [ -n "$SCROLL_LINE" ]; then
    echo "scroll helper:    $SCROLL_LINE"
    echo "scroll peak:      footprint $(mib "$SCROLL_PEAK") MiB (exited 0)"
else
    echo "FAIL: scroll selftest exited $SCROLL_STATUS; log:" >&2
    tail -20 "$SCROLL_LOG" >&2
fi
sleep 0.6
AGENT_SCROLL=$(footprint_bytes "$AGENT_PID")
echo "agent after scroll: footprint $(mib "$AGENT_SCROLL") MiB"

# --- 7. Settings: the panel opens, the config round-trips, it closes ------
SETTINGS_PEAK=0
SETTINGS_STATUS=1
RUST_LOG=info "$HELPER" --settings --selftest >"$SETTINGS_LOG" 2>&1 &
SETTINGS_PID=$!
SETTINGS_PEAK=$(peak_footprint "$SETTINGS_PID")
wait "$SETTINGS_PID"
SETTINGS_STATUS=$?
SETTINGS_PID=
SETTINGS_OK=$(grep -c 'settings selftest: config read/write/fallback/reload all passed' "$SETTINGS_LOG")
if [ "$SETTINGS_STATUS" -eq 0 ] && [ "$SETTINGS_OK" -ge 1 ]; then
    echo "settings helper:  config round trip PASS, footprint $(mib "$SETTINGS_PEAK") MiB (exited 0)"
else
    echo "FAIL: settings selftest exited $SETTINGS_STATUS; log:" >&2
    tail -20 "$SETTINGS_LOG" >&2
fi
sleep 0.6
AGENT_SETTINGS=$(footprint_bytes "$AGENT_PID")
echo "agent after settings: footprint $(mib "$AGENT_SETTINGS") MiB"

echo

# --- 8. Gates -------------------------------------------------------------
status=0
# 12 MiB = 12582912 bytes: the two-binary launcher's measured band is
# 10.9–12.0 MiB, so this is the documented ceiling.
if [ "$AGENT_IDLE" -gt 12582912 ]; then
    echo "FAIL: the agent is above 12 MiB"
    status=1
fi
if [ "$KEPT" -gt 524288 ]; then
    echo "FAIL: the agent kept more than 0.5 MiB after the capture helper exited"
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
if [ "${SHAPES:-0}" -lt 5 ]; then
    echo "FAIL: the annotated selftest committed ${SHAPES:-0} shapes, expected the M2 corpus"
    status=1
fi
if [ -z "${SEED:-}" ]; then
    echo "FAIL: the annotated selftest did not report a composed image"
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
if [ "${PIN_STATUS:-1}" -ne 0 ]; then
    echo "FAIL: the pin helper did not exit cleanly"
    status=1
fi
PIN_LIMIT=$((PIN_MAX_MIB * 1048576))
if [ "${PIN_STEADY:-0}" -gt "$PIN_LIMIT" ]; then
    echo "FAIL: a resident pin used $(mib "$PIN_STEADY") MiB, above ${PIN_MAX_MIB} MiB"
    status=1
fi
if [ -n "${AGENT_PIN:-}" ] && [ $((AGENT_PIN - AGENT_IDLE)) -gt 524288 ]; then
    echo "FAIL: the agent grew by $(mib $((AGENT_PIN - AGENT_IDLE))) MiB while a pin was open"
    status=1
fi
if [ "$OCR_FAILED" -ne 0 ]; then
    echo "FAIL: the OCR helper did not succeed"
    status=1
fi
if [ "$OCR_MS" -gt "$OCR_MAX_MS" ]; then
    echo "FAIL: Vision took ${OCR_MS} ms, above ${OCR_MAX_MS} ms"
    status=1
fi
OCR_LIMIT=$((OCR_MAX_MIB * 1048576))
if [ "${OCR_PEAK:-0}" -gt "$OCR_LIMIT" ]; then
    echo "FAIL: the OCR helper used $(mib "$OCR_PEAK") MiB, above ${OCR_MAX_MIB} MiB"
    status=1
fi
if [ -n "${AGENT_OCR:-}" ] && [ $((AGENT_OCR - AGENT_IDLE)) -gt 524288 ]; then
    echo "FAIL: the agent grew by $(mib $((AGENT_OCR - AGENT_IDLE))) MiB after OCR"
    status=1
fi
if [ "$SCROLL_STATUS" -ne 0 ] || [ -z "$SCROLL_LINE" ]; then
    echo "FAIL: the scrolling long-screenshot selftest did not pass"
    status=1
fi
SCROLL_LIMIT=$((SCROLL_MAX_MIB * 1048576))
if [ "${SCROLL_PEAK:-0}" -gt "$SCROLL_LIMIT" ]; then
    echo "FAIL: the scroll helper used $(mib "$SCROLL_PEAK") MiB, above ${SCROLL_MAX_MIB} MiB"
    status=1
fi
if [ -n "${AGENT_SCROLL:-}" ] && [ $((AGENT_SCROLL - AGENT_IDLE)) -gt 524288 ]; then
    echo "FAIL: the agent grew by $(mib $((AGENT_SCROLL - AGENT_IDLE))) MiB after the scroll helper"
    status=1
fi
if [ "$SETTINGS_STATUS" -ne 0 ] || [ "${SETTINGS_OK:-0}" -lt 1 ]; then
    echo "FAIL: the settings panel selftest did not pass"
    status=1
fi
SETTINGS_LIMIT=$((SETTINGS_MAX_MIB * 1048576))
if [ "${SETTINGS_PEAK:-0}" -gt "$SETTINGS_LIMIT" ]; then
    echo "FAIL: the settings helper used $(mib "$SETTINGS_PEAK") MiB, above ${SETTINGS_MAX_MIB} MiB"
    status=1
fi
if [ -n "${AGENT_SETTINGS:-}" ] && [ $((AGENT_SETTINGS - AGENT_IDLE)) -gt 524288 ]; then
    echo "FAIL: the agent grew by $(mib $((AGENT_SETTINGS - AGENT_IDLE))) MiB after the settings panel"
    status=1
fi
# Helpers delete their hand-off images; nothing may be left behind.
if ls /tmp/koma/pin-*.png >/dev/null 2>&1; then
    echo "FAIL: the pin left its hand-off file behind"
    status=1
fi
if [ "$status" -eq 0 ]; then
    echo "PASS: overlay ${LAT_MS} ms, annotated capture ≤ ${PEAK_MAX_MIB} MiB, pin steady ≤ ${PIN_MAX_MIB} MiB, Vision ${OCR_MS} ms, scroll + settings selftests, resident ≤ 12 MiB, no residue"
fi
exit "$status"
