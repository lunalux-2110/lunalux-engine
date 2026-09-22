#!/bin/bash
# PTP-02 — does BMD_Unit_A embed our audio now that our clock is PTP?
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
# It snapshots both receivers first and restores them on exit, so the
# bench goes back to whatever it was doing.
#
# PTP-03 changed what `--ptp` means: the follower now lives in the
# machine's node service (ADR 0030), so **PTP must be switched on in
# LunaLux Bench's Settings before you run this**. The sender reads that
# service's clock instead of acquiring one of its own, which is why it
# now starts instantly rather than paying `--ptp-wait`. This script
# checks for the service up front rather than letting the sender refuse
# halfway through setting the bench up.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

GROUP="${1:-239.21.10.3}"
IFACE="${2:-en5}"
BOX="http://10.0.0.2:8090"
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
    echo "Switch PTP on in LunaLux Bench's Settings and run this again." >&2
    exit 1
fi

echo "==> snapshotting SDI 1 and SDI 1/Audio"
curl -s --max-time 8 "$CONN/$VID/active" > "$WORK/video.json" || exit 1
curl -s --max-time 8 "$CONN/$AUD/active" > "$WORK/audio.json" || exit 1

restore() {
    trap - EXIT INT TERM   # fire once: TERM already ran us; EXIT must not re-run
    echo
    echo "==> restoring both receivers to what they were"
    for pair in "$VID:video" "$AUD:audio"; do
        id="${pair%%:*}"; which="${pair##*:}"
        python3 - "$CONN/$id/staged" "$WORK/$which.json" <<'PY'
import json, sys, urllib.request
url, path = sys.argv[1], sys.argv[2]
was = json.load(open(path))
body = {
    "master_enable": was.get("master_enable", False),
    "sender_id": was.get("sender_id"),
    "activation": {"mode": "activate_immediate"},
}
if was.get("transport_file", {}).get("data"):
    body["transport_file"] = was["transport_file"]
r = urllib.request.Request(url, data=json.dumps(body).encode(), method="PATCH",
                           headers={"Content-Type": "application/json"})
try:
    with urllib.request.urlopen(r, timeout=10) as resp:
        print(f"   {path}: {resp.status}")
except Exception as e:
    print(f"   {path}: restore failed: {e}")
PY
    done
    [ -n "${PATTERN_PID:-}" ] && kill "$PATTERN_PID" 2>/dev/null
    rm -rf "$WORK"
}
trap restore EXIT INT TERM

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

 Ctrl-C when done — both receivers are restored automatically.
--------------------------------------------------------------------
EOF

while kill -0 "$PATTERN_PID" 2>/dev/null; do sleep 2; done
echo "the pattern stopped on its own"
