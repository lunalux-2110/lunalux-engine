#!/bin/bash
# AUD-01 — measure the converter's audio channel mapping, by ear.
#
#   bash scripts/channel-map-check.sh [group] [iface]
#
# Sends a PTP-locked pattern whose audio is the per-channel
# identification signal (`--tone-ident`): channel n announces itself as n
# beeps, one channel at a time, WITH the number n blinked large on the
# picture at the same time. Patches it onto BMD_Unit_A's SDI 1 and then
# HOLDS until you press Ctrl-C.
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
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

GROUP="${1:-239.21.10.3}"
IFACE="${2:-en5}"
BOX="http://10.0.0.2:8090"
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
for pair in "$VID:SDI 1 (video)" "$AUD:SDI 1/Audio"; do
    id="${pair%%:*}"; label="${pair##*:}"
    code=$(curl -s -o /dev/null -w '%{http_code}' --max-time 8 -X PATCH \
        -H 'Content-Type: application/json' \
        -d '{"master_enable":false,"activation":{"mode":"activate_immediate"}}' \
        "$CONN/$id/staged")
    echo "   unpatched $label -> $code"
done

cleanup() {
    trap - EXIT INT TERM   # fire once: TERM already ran us; EXIT must not re-run
    [ -n "${PATTERN_PID:-}" ] && kill "$PATTERN_PID" 2>/dev/null
    rm -rf "$WORK"
    echo
    echo "==> stopped. SDI 1 is left patched to a sender that has gone away;"
    echo "    the next run of this script resets it. Your table is at:"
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
echo "==> patching SDI 1 (video) and SDI 1/Audio, separately"
python3 scripts/ptp02-patch.py "$OUT/pattern.sdp" | tee "$OUT/patch.log" || exit 1

# ------------------------------------------------------------- the table
cat > "$OUT/channel-map.md" <<TABLE
# BMD_Unit_A SDI 1 — measured audio channel map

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
echo "the pattern stopped on its own"
