#!/bin/bash
# PTP-02 — does converter A embed our audio now that our clock is PTP?
#
#   bash scripts/ptp02-embed-check.sh [group] [iface]
#
# Starts a PTP-locked test pattern with a 1 kHz tone, patches its video
# and audio onto the converter's SDI 1 (separate receivers — the box
# refuses any two-media SDP on one, NMOS-FIX-02's bisection), and then
# HOLDS until you press Ctrl-C so you can listen.
#
# The listening is the point and it is yours: everything a machine can
# check is checked and printed above the pause, but "is the tone coming
# out of SDI 1" is an ear, not an API. This script is why the 45-second
# agent cap is not in the way — a person starts this and it runs as long
# as a person wants.
#
# It RESETS SDI 1's receivers first and UNPATCHES them again on exit,
# rather than snapshotting and restoring around whatever was flowing: a
# deterministic start is worth more than preserving a stream nobody is
# watching (`reset-bench-to-known-good`), and a receiver left pointing at
# a sender that has died wedges this box until someone power-cycles it
# (bench, 2026-09-23). Both ends live in scripts/lib-bench-receivers.sh.
#
# PTP-03 changed what `--ptp` means: the follower now lives in the
# machine's node service (ADR 0030), so **PTP must be switched on in
# LunaLux Settings before you run this**. The sender reads that
# service's clock instead of acquiring one of its own, which is why it
# now starts instantly rather than paying `--ptp-wait`. This script
# checks for the service up front rather than letting the sender refuse
# halfway through setting the bench up.
set -uo pipefail
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib-fleet.sh" || exit 1
cd "$(dirname "$0")/.." || exit 1
source scripts/lib-bench-receivers.sh

GROUP="${1:-239.21.10.3}"
IFACE="${2:-en5}"
# $LUNALUX_BOX overrides the converter's address, which is how this
# script's reset/unpatch path gets driven against a stand-in during
# development instead of only at the bench.
BOX="${LUNALUX_BOX:-http://${LUNALUX_CONVERTER_A}:${LUNALUX_CONVERTER_A_PORT}}"
CONN="$BOX/x-nmos/connection/v1.1/single/receivers"
VID=15ca603c-a351-5d90-86c0-8d965fe6110b   # SDI 1
AUD=80f27354-3665-54d1-a157-ec3c6337db28   # SDI 1/Audio
WORK="$(mktemp -d)"

PATTERN=./target/release/lunalux-pattern
[ -x "$PATTERN" ] || { echo "build it first: cargo build --release -p lunalux-pattern" >&2; exit 1; }

REGION="${LUNALUX_PTP_CLOCK:-$HOME/Library/Caches/LunaLux/ptp-clock.v1}"
if [ ! -e "$REGION" ]; then
    echo "This machine's PTP service is not running, so there is no clock to" >&2
    echo "send on and the converter will refuse the audio (2026-09-20)." >&2
    echo >&2
    echo "Switch PTP on in LunaLux Settings and run this again." >&2
    exit 1
fi

echo "==> resetting SDI 1 and SDI 1/Audio to a clean start"
# A pattern left running from an earlier test sends to the same group, and
# a tone you cannot attribute is not an answer.
pkill -f lunalux-pattern 2>/dev/null && echo "   stopped a pattern left running"
# A receiver that refuses this is wedged, and so is the rest of the run:
# the patch below would get the same 400. Stop here, with the reason.
bench_disable_receivers "$CONN" "$VID:SDI 1 (video)" "$AUD:SDI 1/Audio" || exit 1

cleanup() {
    trap - EXIT INT TERM   # fire once: TERM already ran us; EXIT must not re-run
    echo
    echo "==> unpatching SDI 1 and SDI 1/Audio"
    # Unpatch BEFORE killing the pattern, not after: it is the sender
    # vanishing under a live patch that wedges the video receiver, and
    # while the pattern is still up this is an ordinary unpatch.
    bench_disable_receivers "$CONN" "$VID:SDI 1 (video)" "$AUD:SDI 1/Audio"
    [ -n "${PATTERN_PID:-}" ] && kill "$PATTERN_PID" 2>/dev/null
    CLEANED=1
    rm -rf "$WORK"
}
trap cleanup EXIT INT TERM

echo "==> starting a PTP-locked pattern on $IFACE -> $GROUP"
# --tone-embed: the box's NMOS caps advertise 2ch/1ms as acceptable and
# its receiver answers 200 to that carve, but it only actually EMBEDS its
# native 16ch/125us shape (bench, 2026-09-21). The tone is in phase on
# every channel by default, so a mono-summed monitor pair does not cancel
# it to silence (also the bench, same day).
"$PATTERN" bars --size 1920x1080 --rate 60 --iface "$IFACE" \
    --dest "$GROUP:5004" --with-tone --tone-embed --ptp --ptp-wait 20 \
    --sdp-out "$WORK/pattern.sdp" > "$WORK/pattern.log" 2>&1 &
PATTERN_PID=$!

for _ in $(seq 1 40); do
    [ -s "$WORK/pattern.sdp" ] && break
    kill -0 "$PATTERN_PID" 2>/dev/null || { echo "pattern died:"; cat "$WORK/pattern.log"; exit 1; }
    sleep 1
done
head -1 "$WORK/pattern.log"

if ! grep -q "ts-refclk:ptp=" "$WORK/pattern.sdp"; then
    echo
    echo "!! The pattern did not lock, so it is declaring localmac and this"
    echo "!! test cannot mean anything. That is the honest state, not a bug:"
    echo "!! check the grandmaster is on $IFACE and try again."
    exit 1
fi

echo "==> patching SDI 1 (video) and SDI 1/Audio, separately"
python3 scripts/ptp02-patch.py "$WORK/pattern.sdp" || exit 1

cat <<EOF

--------------------------------------------------------------------
 Everything a machine can check has passed. The rest is your ears.

 Listen to SDI 1's audio on the monitor: a steady 1 kHz tone,
 in phase on all 16 channels — any pair, mono or stereo, hears it.

   - Tone present  -> the converter embeds LunaLux audio. Both halves
                      of the finding hold: a PTP-locked clock (it
                      refused free-running audio, 2026-09-20) AND the
                      native 16ch/125us shape (it silently declined to
                      embed the 2ch/1ms carve its caps advertise,
                      2026-09-21).
   - Silence       -> a real finding: clock locked and declared, shape
                      native, and still no embed — measure, don't
                      guess, and write it up.

 Ctrl-C when done — both receivers are unpatched automatically.
--------------------------------------------------------------------
EOF

while kill -0 "$PATTERN_PID" 2>/dev/null; do sleep 2; done
# Only if it really did: after a Ctrl-C the cleanup above stopped it, and
# saying otherwise reads like the sender fell over on its way out.
[ "${CLEANED:-0}" = 1 ] || echo "the pattern stopped on its own"
