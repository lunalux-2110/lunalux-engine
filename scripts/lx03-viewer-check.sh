#!/bin/bash
# LX-03 — a real 2110 stream from this Mac, on the Linux box's monitor.
#
#   bash scripts/lx03-viewer-check.sh [group] [iface] [host]
#
# Sends 1080p60 colour bars from this Mac's media NIC, opens the viewer
# fullscreen on the Linux box's screen, and then HOLDS until you press
# Ctrl-C. The looking is the point and it is yours: a machine can count
# packets and write a PNG, and both are done here, but "is that a correct
# picture, moving, with no tearing" is an eye.
#
# This is a human-run script with no agent waiting on it, so hold it for
# as long as you like. Everything a machine can check is checked and
# printed above the pause, and the whole run — snapshots, both ends'
# counters, the machine's own facts — lands in one folder under
# fixtures/validation/ so the answer leaves the bench as a file.
#
# It RESETS first, stopping any pattern or viewer left running at either
# end, rather than preserving whatever was flowing. A deterministic start
# is worth more than a stream nobody is watching.
#
# What to look for, and what is not a fault:
#   - the bars should be still and the diagonal band should move smoothly;
#   - `damaged` and `lost` on the overlay should stay at 0;
#   - the overlay's `display` fps is the MONITOR's refresh, not the
#     stream's. On a 30 Hz display a 60 fps stream correctly shows every
#     second frame. the Linux box's 4K monitor does 60 — it read 29.9 only
#     while a DisplayPort cable that could not carry 4K at 60 was in the
#     way (LX-05), so a 30 there now means check the cable.
set -uo pipefail
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib-fleet.sh" || exit 1
cd "$(dirname "$0")/.." || exit 1

GROUP="${1:-239.21.10.30}"
IFACE="${2:-en5}"
HOST="${3:-${LUNALUX_LINUX}}"
PORT=5004
STAMP="$(date +%Y%m%d-%H%M%S)"
OUT="fixtures/validation/lx-03-viewer/$STAMP"
REMOTE_DIR="lunalux/scratch/lx03"  # LX-08: the layout's scratch

PATTERN=./target/release/lunalux-pattern
[ -x "$PATTERN" ] || { echo "build it first: cargo build --release -p lunalux-pattern" >&2; exit 1; }
ssh -o ConnectTimeout=5 -o BatchMode=yes "$HOST" true 2>/dev/null || {
    echo "cannot ssh $HOST" >&2; exit 1; }
mkdir -p "$OUT" || exit 1

# The viewer must be a build, not a checkout: this script drives the
# installed binary so that what you look at is what `linux-dev-update.sh`
# put there.
VIEWER='$HOME/.local/bin/viewer-dev'
ssh "$HOST" "test -x $VIEWER" || {
    echo "$HOST has no installed viewer — run there first:" >&2
    echo "  bash ~/lunalux/engine/scripts/linux-dev-update.sh" >&2
    exit 1; }

cleanup() {
    echo ""
    echo "==> stopping"
    ssh "$HOST" "pkill -f viewer-dev" 2>/dev/null
    pkill -f "$PATTERN" 2>/dev/null
    # Bring back whatever the far end wrote before it died.
    scp -q "$HOST:$REMOTE_DIR/*" "$OUT/" 2>/dev/null
    echo "==> $OUT"
    ls -1 "$OUT" 2>/dev/null | sed 's/^/    /'
}
trap cleanup EXIT INT TERM

# ---------------------------------------------------------------- reset
echo "==> resetting both ends"
pkill -f lunalux-pattern 2>/dev/null && echo "   stopped a pattern left running here"
ssh "$HOST" "pkill -f viewer-dev" 2>/dev/null && echo "   stopped a viewer left running there"
ssh "$HOST" "rm -rf $REMOTE_DIR && mkdir -p $REMOTE_DIR"

# ------------------------------------------------------- what this is on
echo "==> the machines"
{
    echo "# sender: $(hostname) on $IFACE"
    ifconfig "$IFACE" 2>/dev/null | sed -n 's/^[[:space:]]*inet /  inet /p'
    echo "# receiver: $HOST"
    ssh "$HOST" 'echo "  kernel: $(uname -r)"
        echo "  gpu: $(nvidia-smi --query-gpu=name,driver_version --format=csv,noheader 2>/dev/null || echo none)"
        echo "  media nic: $(ip -br addr show ens6 2>/dev/null)"
        export XDG_RUNTIME_DIR=/run/user/1000 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus
        echo "  display mode: $(gdbus call --session --dest org.gnome.Mutter.DisplayConfig \
             --object-path /org/gnome/Mutter/DisplayConfig \
             --method org.gnome.Mutter.DisplayConfig.GetCurrentState 2>/dev/null \
             | grep -oE "[0-9]+x[0-9]+@[0-9.]+" | head -1)"'
} 2>&1 | tee "$OUT/machines.txt"

# ------------------------------------------------------------- the stream
echo ""
echo "==> sending 1920x1080@60 bars to $GROUP:$PORT on $IFACE"
"$PATTERN" bars --size 1920x1080 --rate 60 --moving \
    --dest "$GROUP:$PORT" --iface "$IFACE" \
    --sdp-out "$OUT/stream.sdp" --log "$OUT/sender.jsonl" \
    > "$OUT/sender.log" 2>&1 &
SENDER=$!
sleep 3
kill -0 "$SENDER" 2>/dev/null || { echo "the sender died:"; cat "$OUT/sender.log"; exit 1; }
scp -q "$OUT/stream.sdp" "$HOST:$REMOTE_DIR/stream.sdp" || exit 1

# ------------------------------------------------------------- the viewer
echo "==> opening the viewer on $HOST's monitor"
ssh "$HOST" "export XDG_RUNTIME_DIR=/run/user/1000 WAYLAND_DISPLAY=wayland-0
    nohup $VIEWER --sdp $REMOTE_DIR/stream.sdp --iface ens6 --fullscreen \
        --snapshot $REMOTE_DIR/viewer.png --snapshot-after 8 \
        --log $REMOTE_DIR/viewer.jsonl > $REMOTE_DIR/viewer.log 2>&1 &
    echo started" || exit 1
sleep 12
ssh "$HOST" "cat $REMOTE_DIR/viewer.log" | sed 's/^/    /'

echo ""
echo "============================================================"
echo "  Look at $HOST's monitor."
echo ""
echo "  Still bars, a smoothly moving diagonal band, and the"
echo "  overlay's damaged/lost counters at 0. Press 'h' in the"
echo "  window to hide the overlay, 'q' or esc to quit the viewer."
echo ""
echo "  The overlay's 'display' fps is the monitor's refresh, not"
echo "  the stream's. It should read ~60; if it reads ~30, the"
echo "  DisplayPort cable is the first suspect, not the viewer."
echo ""
echo "  Ctrl-C here when you have seen enough. Everything is"
echo "  being collected into $OUT."
echo "============================================================"
echo ""

# Hold. Nothing is waiting on this but you.
while kill -0 "$SENDER" 2>/dev/null; do sleep 5; done
echo "the sender stopped on its own — see $OUT/sender.log"
