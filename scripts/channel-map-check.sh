#!/bin/bash
# AUD-01 — measure the converter's audio channel mapping, by ear.
#
#   bash scripts/channel-map-check.sh [group] [iface]
#
# Sends a PTP-locked pattern whose audio is the per-channel
# identification signal (`--tone-ident`): channel n announces itself as n
# beeps, one channel at a time, WITH the number n blinked large on the
# picture at the same time. Routes it onto converter A's SDI 1 and then
# HOLDS until you press Ctrl-C.
#
# The route is made by the engine, not by this script (UI-04): the
# pattern advertises itself on this machine's node as
# "<machine>.Channel ID", and the engine's Connections makes the route
# exactly as its Patch button would — audio following video onto
# SDI 1/Audio. With no engine running it falls back to patching the box
# directly (scripts/ptp02-patch.py), and says so.
#
# The same signal needs no script at all now: LunaLux Settings → Test
# Pattern Sender, tick Channel ID, Shape "SDI embed", Start, and route it
# to SDI 1 from Connections.
#
# The measurement is the point and it is yours. Everything a machine can
# check is checked and printed above the pause, but "which stream channel
# is coming out of which SDI channel" is a person at a monitor, not an
# API — which is exactly the question `ptp02-embed-check.sh` could not
# answer, because every channel there carries the same tone.
#
# You read the answer off the SCREEN, not out of the count (AUD-02). The
# first try at this was audio only, and at the bench on 2026-09-23 the
# beeps turned out to be uncountable by ear — four against five is not a
# distinction a person can hold. The numeral is that fix: it names the
# stream channel that is sounding, so a picture showing "1" while SDI 3
# is the channel you can hear IS the +2 offset, measured.
#
# This is a human-run script with no agent waiting on it, so run it for
# as long as you like. It writes a table for you to fill in under the
# results folder, so the answer leaves the bench as a file.
#
# It RESETS the bench first — unpatches SDI 1's receivers and stops any
# pattern still running from a previous test — rather than snapshotting
# and restoring around whatever was flowing. A deterministic start is
# worth more than preserving a stream nobody is watching.
#
# It also UNPATCHES on the way out, before it stops the pattern. A
# receiver left pointing at a sender that has died wedges this box: it
# then refuses every request, unpatch included, until someone
# power-cycles it (bench, 2026-09-23). Both ends of that discipline live
# in scripts/lib-bench-receivers.sh.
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
# This machine's engine, whose Connections makes the route.
ENGINE="${LUNALUX_ENGINE:-http://127.0.0.1:7810}"
CONN="$BOX/x-nmos/connection/v1.1/single/receivers"
VID=15ca603c-a351-5d90-86c0-8d965fe6110b   # SDI 1
AUD=80f27354-3665-54d1-a157-ec3c6337db28   # SDI 1/Audio
WORK="$(mktemp -d)"
STAMP="$(date +%Y%m%d-%H%M%S)"
# In-repo with the rest of this project's bench evidence, so the table you
# fill in is a file a later session can read without you carrying it.
OUT="fixtures/validation/aud-01-channel-map/$STAMP"

PATTERN=./target/release/lunalux-pattern
[ -x "$PATTERN" ] || { echo "build it first: cargo build --release -p lunalux-pattern" >&2; exit 1; }
mkdir -p "$OUT" || exit 1

# ---------------------------------------------------------------- reset
echo "==> resetting the bench to a clean start"
pkill -f lunalux-pattern 2>/dev/null && echo "   stopped a pattern left running"
# A receiver that refuses this is wedged, and so is the rest of the run:
# the patch below would get the same 400. Stop here, with the reason.
bench_disable_receivers "$CONN" "$VID:SDI 1 (video)" "$AUD:SDI 1/Audio" || exit 1

cleanup() {
    trap - EXIT INT TERM   # fire once: TERM already ran us; EXIT must not re-run
    echo
    echo "==> unpatching SDI 1's receivers"
    # Unpatch BEFORE killing the pattern, not after: it is the sender
    # vanishing under a live patch that wedges the video receiver, and
    # while the pattern is still up this is an ordinary unpatch.
    bench_disable_receivers "$CONN" "$VID:SDI 1 (video)" "$AUD:SDI 1/Audio"
    [ -n "${PATTERN_PID:-}" ] && kill "$PATTERN_PID" 2>/dev/null
    CLEANED=1
    rm -rf "$WORK"
    echo
    if [ "$BENCH_RECEIVERS_WEDGED" = 0 ]; then
        echo "==> stopped. SDI 1's receivers are disabled, not left pointing"
        echo "    at a sender that has gone away."
    else
        echo "==> stopped, but SDI 1 is NOT clean: the box refused the unpatch."
        echo "    Power-cycle the converter before the next test."
    fi
    echo "    Your table is at:"
    echo "    $OUT/channel-map.md"
}
trap cleanup EXIT INT TERM

# -------------------------------------------------------------- the send
echo
echo "==> starting a PTP-locked ident pattern on $IFACE -> $GROUP"
# --tone-embed is the only shape this box actually embeds: 16 channels at
# 125 us. Its NMOS caps advertise 2ch/1ms and its receiver answers 200 to
# that carve, then silently declines to embed it (bench, 2026-09-21).
"$PATTERN" bars --size 1920x1080 --rate 60 --iface "$IFACE" \
    --dest "$GROUP:5004" --with-tone --tone-embed --tone-ident --ptp --ptp-wait 20 \
    --label "Channel ID" \
    --sdp-out "$WORK/pattern.sdp" > "$OUT/pattern.log" 2>&1 &
PATTERN_PID=$!

for _ in $(seq 1 40); do
    [ -s "$WORK/pattern.sdp" ] && break
    kill -0 "$PATTERN_PID" 2>/dev/null || { echo "pattern died:"; cat "$OUT/pattern.log"; exit 1; }
    sleep 1
done
cp "$WORK/pattern.sdp" "$OUT/pattern.sdp"
grep -E '^pattern: \+' "$OUT/pattern.log"

if ! grep -q "ts-refclk:ptp=" "$OUT/pattern.sdp"; then
    echo
    echo "!! The pattern did not lock, so it is declaring localmac and this"
    echo "!! box will not embed the audio at all (it refused free-running"
    echo "!! audio outright, 2026-09-20). Check the grandmaster is on $IFACE."
    exit 1
fi

echo
echo "==> routing it to SDI 1 from Connections"
python3 scripts/route-in-connections.py "Channel ID" "$VID" "$ENGINE" | tee "$OUT/patch.log"
ROUTED=${PIPESTATUS[0]}
if [ "$ROUTED" = 2 ]; then
    # The engine (or either end) was not there to ask. The hand path is
    # still a first-class path: patch the box directly, as this script
    # always did.
    echo "==> no route from Connections, so patching SDI 1 (video) and SDI 1/Audio directly"
    python3 scripts/ptp02-patch.py "$OUT/pattern.sdp" | tee -a "$OUT/patch.log" || exit 1
elif [ "$ROUTED" != 0 ]; then
    exit 1
fi

# ------------------------------------------------------------- the table
cat > "$OUT/channel-map.md" <<TABLE
# converter A SDI 1 — measured audio channel map

Run: $STAMP · group $GROUP · iface $IFACE
Signal: \`pattern bars --with-tone --tone-embed --tone-ident --ptp\`
(16 channels, channel n = n beeps + the numeral n blinked n times on the
picture, one channel at a time, ~54 s a cycle)

Put the monitor on one SDI channel.
Wait until you hear beeps.
Write down the number that is on the screen while you hear them.
That number is the stream channel arriving on that SDI channel.

| SDI ch | number on screen | => stream ch |
| -----: | ---------------: | -----------: |
|      1 |                  |              |
|      2 |                  |              |
|      3 |                  |              |
|      4 |                  |              |
|      5 |                  |              |
|      6 |                  |              |
|      7 |                  |              |
|      8 |                  |              |
|      9 |                  |              |
|     10 |                  |              |
|     11 |                  |              |
|     12 |                  |              |
|     13 |                  |              |
|     14 |                  |              |
|     15 |                  |              |
|     16 |                  |              |

Standing hypothesis (bench, 2026-09-21): a **+2 offset** — stream ch1
lands on SDI ch3, so SDI n carries stream n-2 and stream 15 and 16 land
where SDI 1 and 2 would be, or nowhere. The box has no mapping setting;
its only audio control is an embedded-channel-count picker.

The 2026-09-23 pass got as far as "audio starts at SDI 3, nothing on SDI
1-2" and could go no further by ear: that is equally a +2 offset and a
box that drops stream ch1 and ch2. The numeral separates them.
Hear beeps on SDI 3 while the screen says **1** -> +2 offset.
Hear beeps on SDI 3 while the screen says **3** -> no offset, ch1 and
ch2 are being dropped instead.

Confirmed / refuted:

Notes:
TABLE

cat <<EOF

--------------------------------------------------------------------
 Everything a machine can check has passed. The rest is yours.

 The audio on SDI 1 is the channel ident. One channel sounds at a
 time, in order.

 A BIG NUMBER now blinks in the middle of the picture.
 It is the STREAM channel that is sounding right now.
 It blinks once per beep, so you can see the two are the same channel.

 Read the number. Do not count the beeps.

 To measure the map:

   1. Put the monitor on one SDI channel.
   2. Wait until you hear beeps.
   3. Look at the screen. Write down the number you see.
   4. That number is the STREAM channel arriving on that SDI channel.
   5. Move to the next SDI channel and repeat.

 A full cycle of 16 channels is about 54 s, so that is the longest you
 will wait for a channel to come round.

 If your monitor sums a PAIR and cannot isolate one channel, you will
 hear two bursts in a row and see two different numbers. That is still
 an answer: note both numbers against the pair. The counts never
 overlap, and they never cancel, whatever the monitor does with them.

 What we expect to find (2026-09-21, to be confirmed here):
   a +2 offset — stream ch1 comes out of SDI ch3.
   Beeps on SDI 3 while the screen says 1  -> +2 offset, measured.
   Beeps on SDI 3 while the screen says 3  -> no offset, and ch1 and
   ch2 are being dropped instead. That is the reading 2026-09-23
   could not separate by ear.

 Fill in the table as you go:
   $OUT/channel-map.md

 Ctrl-C when done.
--------------------------------------------------------------------
EOF

while kill -0 "$PATTERN_PID" 2>/dev/null; do sleep 2; done
# Only if it really did: after a Ctrl-C the cleanup above stopped it, and
# saying otherwise reads like the sender fell over on its way out.
[ "${CLEANED:-0}" = 1 ] || echo "the pattern stopped on its own"
