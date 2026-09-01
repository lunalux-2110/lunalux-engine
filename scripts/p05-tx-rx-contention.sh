#!/bin/bash
# P-05's measurement: what *transmitting* costs the streams already
# arriving, in steady state, on the owner's bench.
#
#   bash scripts/p05-tx-rx-contention.sh <arm> [label]
#
#     rx           three converter streams arriving on en5, nothing sent
#     rxtx         ...and one 1080p60 sender on the same interface
#     rxtx-other   ...and that sender on a *different* interface (TXIFACE,
#                  default bridge0) — if the loss follows the sender rather
#                  than the adapter, it is the machine and not the NIC
#     rxtx-dense   ...and the sender at --payload-budget 604: twice the
#                  packets for the same picture bits. The discriminator
#                  between per-packet work and bandwidth, and it needs no
#                  jumbo MTU on the switch to ask the question
#     rxtx-half    ...and the sender at 30 fps: half the packets and half
#                  the bits, the other end of the same axis
#
# The arms differ in one thing each. Run them alternating and in pairs, as
# `fixtures/validation/2026-08-31-timing-through-the-switch` did, so a
# comparison is between neighbours on an otherwise idle machine.
#
# What it records, beyond the receiver's own counters: `netstat -ibd`
# (whose Drop column is the driver's input queue), `netstat -s`, and the
# BPF tap's own overrun count — which viewer-dev only started printing in
# this task. The three of them together say *where* a packet died, which
# is the question the 08-31 evidence could not answer.
#
# Run length is capped at 45 s (CLAUDE.md): 45 s characterises any failure
# this project has had, and a longer run is the owner's call.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

ARM="${1:?usage: p05-tx-rx-contention.sh <rx|rxtx|rxtx-other|rxtx-dense|rxtx-half> [label]}"
LABEL="${2:-$ARM}"
# Reject an unknown arm rather than falling through the case below, which
# would start a default sender under whatever name the caller passed — a
# run labelled `rx` that is quietly transmitting is contaminated evidence,
# and this script produced three of them before this check existed.
case "$ARM" in
    rx|rxtx|rxtx-other|rxtx-dense|rxtx-half) ;;
    *) echo "p05: unknown arm '$ARM'" >&2; exit 1 ;;
esac
IFACE="${IFACE:-en5}"
TXIFACE="${TXIFACE:-bridge0}"
SECS="${SECS:-45}"
# How many of the converter's outputs are feeding en5. Three is the
# geometry the 08-31 evidence and this brief are written against; the
# variable exists because the bench is not always in that configuration,
# and a run at a different count must say so rather than look like one.
STREAMS="${STREAMS:-3}"
if [ "$SECS" -gt 45 ]; then
    echo "p05: $SECS s exceeds the 45 s cap; get the owner's go-ahead" >&2
    exit 1
fi

PATTERN="${PATTERN:-target/release/lunalux-pattern}"
VIEWER="${VIEWER:-target/release/viewer-dev}"
for bin in "$PATTERN" "$VIEWER"; do
    [ -x "$bin" ] || { echo "p05: build first (cargo build --release)" >&2; exit 1; }
done

ROOT="fixtures/validation/2026-09-01-p-05-tx-rx-contention"
SDP_DIR="$ROOT/sdp"
OUT="$ROOT/$LABEL"
mkdir -p "$OUT"

PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [ -n "$p" ] && kill "$p" 2>/dev/null; done; }
trap cleanup EXIT INT TERM
# A backgrounded sleep waited on, not a foreground one: bash defers a
# pending trap until the foreground command returns, so a plain `sleep`
# would sit on Ctrl-C for its whole duration (P-01 learned this here).
sleep_i() { sleep "$1" & wait $!; }

counters() { # <suffix> — the layered brackets, all three layers at once
    { date +%s; netstat -ibd -I "$IFACE"; netstat -ibd -I "$TXIFACE"; } > "$OUT/netstat-ib-$1.txt" 2>&1
    netstat -s > "$OUT/netstat-s-$1.txt" 2>&1
}

{
    date
    hostname
    sw_vers
    echo "commit: $(git rev-parse --short HEAD) $(git symbolic-ref --short HEAD 2>/dev/null)"
    echo "arm: $ARM  label=$LABEL iface=$IFACE txiface=$TXIFACE secs=$SECS streams=$STREAMS"
    sysctl -n hw.model machdep.cpu.brand_string hw.ncpu \
        hw.perflevel0.logicalcpu hw.perflevel1.logicalcpu
    sysctl debug.bpf_maxbufsize net.link.generic.system.rcvq_maxlen kern.ipc.maxsockbuf
    ifconfig "$IFACE"
    echo "--- load before the run"
    uptime
    # The second sample, not the first: `top`'s first reports every
    # process at 0.0%, which looks exactly like an idle machine.
    top -l 2 -n 8 -o cpu -stats pid,cpu,command 2>/dev/null | tail -10
    echo "--- thermal"
    pmset -g therm
} > "$OUT/env.txt" 2>&1

# The sender, when the arm has one. Every case is one 1080p60 stream
# differing in exactly one parameter from the plain `rxtx`.
start_sender() { # <duration>
    local iface="$IFACE" rate=60 extra=()
    case "$ARM" in
        rxtx)       ;;
        rxtx-other) iface="$TXIFACE" ;;
        rxtx-dense) extra=(--payload-budget 604) ;;
        rxtx-half)  rate=30 ;;
    esac
    "$PATTERN" bars --size 1920x1080 --rate "$rate" --iface "$iface" \
        --dest 239.10.10.9:5009 --ttl 1 --duration "$1" \
        --sdp-out "$OUT/tx.sdp" --interval 1 --json ${extra[@]+"${extra[@]}"} \
        > "$OUT/tx.jsonl" 2> "$OUT/tx.err" &
    TX=$!
    PIDS+=("$TX")
}

counters pre

# The sender goes first and is given time to settle, because this arm is
# about the *steady state* of transmitting — not about the transition,
# which P-04 measured separately and found to cost nothing.
if [ "$ARM" != rx ]; then
    start_sender $((SECS + 14))
    sleep_i 6
fi

SDPS=()
for i in $(seq 1 "$STREAMS"); do SDPS+=(--sdp "$SDP_DIR/sdi$i.sdp"); done
"$VIEWER" "${SDPS[@]}" \
    --iface "$IFACE" --duration "$SECS" > "$OUT/receiver.out" 2> "$OUT/receiver.err" &
RX=$!
PIDS+=("$RX")

# What every LunaLux thread was doing while it happened, once a second —
# the RT reservations are reported by the tools themselves, this is the
# CPU that was actually spent against them.
: > "$OUT/threads.txt"
(
    while kill -0 "$RX" 2>/dev/null; do
        { date +%s; ps -eo pid=,pcpu=,ucomm= | grep -E 'lunalux|viewer-dev' | grep -v grep; echo; } \
            >> "$OUT/threads.txt" 2>&1
        sleep 1
    done
) &
SAMPLER=$!
PIDS+=("$SAMPLER")

wait "$RX" 2>/dev/null
kill "$SAMPLER" 2>/dev/null
counters post

echo "p05: $OUT"
