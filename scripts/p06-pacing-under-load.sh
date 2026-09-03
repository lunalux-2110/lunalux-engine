#!/bin/bash
# P-06's measurement: why the sender's pacing steps from clean to
# sustained late waves at t≈80 s, and what each single role costs this
# machine on its own.
#
#   bash scripts/p06-pacing-under-load.sh <arm> [label]
#
# `P06_SAMPLE=1` adds two `sample` profiles of the sender. It perturbs the
# thing being measured — see below — so profiling and pacing runs are
# separate runs, never the same one.
#
#     tx      one 1080p60 sender on en5, nothing received
#     rx      two converter streams received and displayed, nothing sent
#     rxtx    both at once — the geometry the first trace was taken in
#
# The three arms are the brief's Question 2 written as a script: `tx` and
# `rx` are the single-role envelopes, `rxtx` is the combined geometry, and
# the difference between them separates "this machine cannot pace a send"
# from "receive load steals the pacer's core".
#
# ## Run length
#
# 45 s by default, which is the standing cap (CLAUDE.md). The sender's
# onset is at t≈80 s, so the `tx` and `rx` envelopes cannot be
# characterised inside it; the owner authorised a longer run for those two
# arms specifically on 2026-09-02, and `P06_LONG=1` is that authorisation
# made explicit at the call site. `rxtx` stays at 45 s.
#
# ## What it records that p05 did not
#
# - **Machine power and temperature, once a second, without root.**
#   `powermetrics` needs a password this session cannot supply, so the
#   thermal hypothesis is tested through `IOPMPowerSource`'s
#   `SystemPowerIn` (milliwatts drawn at the wall) and the battery's own
#   `Temperature`/`VirtualTemperature`. Package power flattening while
#   demand keeps rising is what throttling looks like from outside.
# - **Per-thread CPU**, not per-process: `ps -M` splits the sender into
#   its render, packetize and TX threads, and the brief's 108.6% is a
#   process figure that hides which of the three is spending it.
# - **A profile either side of the onset.** `sample` is run twice on the
#   sender: once early (quiet) and once late (after the step), so the two
#   can be diffed rather than described.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

ARM="${1:?usage: p06-pacing-under-load.sh <tx|rx|rxtx> [label]}"
LABEL="${2:-$ARM}"
case "$ARM" in
    tx|rx|rxtx) ;;
    *) echo "p06: unknown arm '$ARM'" >&2; exit 1 ;;
esac

IFACE="${IFACE:-en5}"
SECS="${SECS:-45}"
# The cap, and the one documented way past it. `rxtx` is never exempt:
# the combined geometry's question is answered in 45 s.
CAP=45
if [ "${P06_LONG:-0}" = 1 ] && [ "$ARM" != rxtx ]; then CAP=150; fi
if [ "$SECS" -gt "$CAP" ]; then
    echo "p06: ${SECS}s exceeds the ${CAP}s cap for arm '$ARM'; get the owner's go-ahead" >&2
    exit 1
fi

PATTERN="${PATTERN:-target/release/lunalux-pattern}"
VIEWER="${VIEWER:-target/release/viewer-dev}"
for bin in "$PATTERN" "$VIEWER"; do
    [ -x "$bin" ] || { echo "p06: build first (cargo build --release)" >&2; exit 1; }
done

SDP_DIR="${SDP_DIR:-fixtures/validation/2026-09-01-p-05-tx-rx-contention/sdp}"
# Two streams, because two is the geometry the first trace was taken in
# ("one per converter"); this bench has one converter with three SDI
# inputs, so it is two of those. The load is what the question is about.
STREAMS="${STREAMS:-2}"

ROOT="fixtures/validation/2026-09-02-p-06-pacing-under-load"
OUT="$ROOT/$LABEL"
mkdir -p "$OUT"

PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [ -n "$p" ] && kill "$p" 2>/dev/null; done; }
trap cleanup EXIT INT TERM
# Backgrounded and waited on, so a pending trap is not deferred for the
# whole sleep (P-01 learned this in the p05 script).
sleep_i() { sleep "$1" & wait $!; }

counters() { # <suffix>
    { date +%s; netstat -ibd -I "$IFACE"; } > "$OUT/netstat-ib-$1.txt" 2>&1
    netstat -s > "$OUT/netstat-s-$1.txt" 2>&1
}

{
    date
    hostname
    sw_vers
    echo "commit: $(git rev-parse --short HEAD) $(git symbolic-ref --short HEAD 2>/dev/null)"
    echo "arm: $ARM  label=$LABEL iface=$IFACE secs=$SECS streams=$STREAMS cap=$CAP"
    sysctl -n hw.model machdep.cpu.brand_string hw.ncpu \
        hw.perflevel0.logicalcpu hw.perflevel1.logicalcpu
    ifconfig "$IFACE" | head -6
    echo "--- power source (a throttling question starts here)"
    pmset -g ps
    pmset -g | grep -iE 'lowpowermode|powernap'
    echo "--- load before the run"
    uptime
    # The second sample, not the first: `top`'s first reports every
    # process at 0.0%, which looks exactly like an idle machine.
    top -l 2 -n 8 -o cpu -stats pid,cpu,command 2>/dev/null | tail -10
} > "$OUT/env.txt" 2>&1

counters pre

TX=""
RX=""

start_sender() { # <duration>
    "$PATTERN" bars --size 1920x1080 --rate 60 --iface "$IFACE" \
        --dest 239.10.10.9:5009 --ttl 1 --duration "$1" \
        --sdp-out "$OUT/tx.sdp" --interval 1 --json --log "$OUT/tx-log.jsonl" \
        > "$OUT/tx.jsonl" 2> "$OUT/tx.err" &
    TX=$!
    PIDS+=("$TX")
}

start_receiver() { # <duration>
    local sdps=()
    for i in $(seq 1 "$STREAMS"); do sdps+=(--sdp "$SDP_DIR/sdi$i.sdp"); done
    "$VIEWER" "${sdps[@]}" --iface "$IFACE" --duration "$1" \
        --log "$OUT/rx-log.jsonl" > "$OUT/receiver.out" 2> "$OUT/receiver.err" &
    RX=$!
    PIDS+=("$RX")
}

# The sender goes first and is given six seconds to settle wherever both
# roles are running, matching p05 so the two sets of numbers compare.
case "$ARM" in
    tx)   start_sender "$SECS" ;;
    rx)   start_receiver "$SECS" ;;
    rxtx) start_sender $((SECS + 14)); sleep_i 6; start_receiver "$SECS" ;;
esac

# Whichever process defines the run's length is the one to wait on.
case "$ARM" in
    tx) MAIN=$TX ;;
    *)  MAIN=$RX ;;
esac

# ---------------------------------------------------------------------
# The samplers. All three are cheap, and all three run for exactly as
# long as the run does.
# ---------------------------------------------------------------------

# Per-thread CPU for every LunaLux process, once a second. `ps -M` is the
# split the brief's 108.6% process figure is missing.
: > "$OUT/threads.txt"
(
    while kill -0 "$MAIN" 2>/dev/null; do
        {
            date +%s
            for p in ${TX:+$TX} ${RX:+$RX}; do
                kill -0 "$p" 2>/dev/null && ps -M -p "$p" 2>/dev/null
            done
            echo
        } >> "$OUT/threads.txt" 2>&1
        sleep 1
    done
) & PIDS+=("$!")

# The machine itself: what it is drawing and how warm it is. Without root
# this is the whole of the thermal evidence, so it is sampled at the same
# cadence as everything else and written as one CSV a plot can read.
echo "epoch,system_power_mw,system_load_mw,batt_temp_c,virtual_temp_c" > "$OUT/machine.csv"
(
    while kill -0 "$MAIN" 2>/dev/null; do
        pwr=$(ioreg -rc IOPMPowerSource -d1 2>/dev/null \
              | tr ',' '\n' | grep -E '"(SystemPowerIn|SystemLoad)"=' \
              | sed 's/.*=//' | tr '\n' ' ')
        tmp=$(ioreg -rc AppleSmartBattery -d1 2>/dev/null \
              | grep -E '^ *"(Temperature|VirtualTemperature)" =' \
              | sed 's/.*= //' | tr '\n' ' ')
        # SystemLoad and SystemPowerIn are milliwatts; the two
        # temperatures are hundredths of a degree Celsius.
        echo "$(date +%s),$(echo "$pwr $tmp" | awk \
            '{printf "%s,%s,%.2f,%.2f", $1, $2, $3/100, $4/100}')" \
            >> "$OUT/machine.csv"
        sleep 1
    done
) & PIDS+=("$!")

# Two profiles of the sender, either side of the onset. `sample` needs no
# privileges for a process this user owns, and its 5 s windows are placed
# so that on a long run the first lands in the clean stretch and the
# second well after the step the first trace found at t≈82 s.
#
# Off unless asked for, because it is not free: the 45 s baseline run
# measured `sample`'s 5 s window costing the pacer 100 missed boundaries
# and 2 126 late packets, in a run that was otherwise perfectly clean
# either side of it. A profile is worth that; a lateness measurement
# taken through one is not a lateness measurement.
if [ -n "$TX" ] && [ "${P06_SAMPLE:-0}" = 1 ]; then
    (
        sleep 25; kill -0 "$TX" 2>/dev/null && \
            sample "$TX" 5 -f "$OUT/sample-early.txt" >/dev/null 2>&1
        if [ "$SECS" -gt 100 ]; then
            sleep 75; kill -0 "$TX" 2>/dev/null && \
                sample "$TX" 5 -f "$OUT/sample-late.txt" >/dev/null 2>&1
        fi
    ) & PIDS+=("$!")
fi

wait "$MAIN" 2>/dev/null
counters post

echo "p06: $OUT"
