#!/bin/bash
# LX-05: the Linux viewer's operator UI, checked by eye on the Linux box.
#
#   bash scripts/lx05-linux-ui-check.sh [iface] [host] [remote-iface]
#
# Run it on this Mac while you can see the Linux box's monitor. It sends two
# streams from this Mac, puts LunaLux's windows on the Linux box's screen, and
# at each step asks what you see. Your answers go into the run folder
# beside the snapshots, so the confirmation leaves the bench as a file.
#
# The three steps:
#   1. LunaLux Viewer, WINDOWED: a title bar, resizable, the stats
#      overlay, and the cat icon in the dock.
#   2. LunaLux Multiviewer: a 2x2 wall, two tiles fed and labelled, two
#      marked empty, and the same icon.
#   3. The app grid: LunaLux Viewer is there with its icon, and clicking
#      it explains itself in a dialog rather than doing nothing.
#
# Nobody waits on this but you, so take as long as you like at each
# question. It RESETS first, stopping any pattern here and any viewer or
# wall there, and it stops everything it started when it ends (Ctrl-C
# included). It changes no settings on either machine.
#
# Needs: a release lunalux-pattern here (cargo build --release -p
# lunalux-pattern), and the LX-05 build installed on the Linux box with
#   bash scripts/linux-dev-update.sh
# which is also what puts the launchers and icons in place.
set -uo pipefail
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib-fleet.sh" || exit 1
cd "$(dirname "$0")/.." || exit 1

IFACE="${1:-en5}"
HOST="${2:-${LUNALUX_LINUX}}"
RIFACE="${3:-ens6}"
BARS="239.21.10.30:5004"
GRID="239.21.10.31:5004"
STAMP="$(date +%Y%m%d-%H%M%S)"
OUT="fixtures/validation/lx-05-linux-ui/$STAMP"
REMOTE_DIR="lunalux/scratch/lx05"  # LX-08: the layout's scratch
GUI='export XDG_RUNTIME_DIR=/run/user/1000 WAYLAND_DISPLAY=wayland-0 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus'

PATTERN=./target/release/lunalux-pattern
[ -x "$PATTERN" ] || { echo "build it first: cargo build --release -p lunalux-pattern" >&2; exit 1; }
ssh -o ConnectTimeout=5 -o BatchMode=yes "$HOST" true 2>/dev/null || {
    echo "cannot ssh $HOST" >&2; exit 1; }
VIEWER='$HOME/.local/bin/lunalux-viewer-dev'
WALL='$HOME/.local/bin/lunalux-multiview'
ssh "$HOST" "test -x $VIEWER && test -x $WALL && test -f ~/.local/share/applications/org.lunalux.viewer.desktop" || {
    echo "$HOST does not have the LX-05 build installed — run there first:" >&2
    echo "  bash ~/lunalux/engine/scripts/linux-dev-update.sh" >&2
    exit 1; }
mkdir -p "$OUT" || exit 1
ANSWERS="$OUT/owner-confirmation.txt"

stop_remote() { ssh "$HOST" "pkill -f lunalux-viewer-dev; pkill -f lunalux-multiview" 2>/dev/null; }

cleanup() {
    echo ""
    echo "==> stopping"
    stop_remote
    pkill -f "$PATTERN" 2>/dev/null
    scp -q "$HOST:$REMOTE_DIR/*" "$OUT/" 2>/dev/null
    echo "==> $OUT"
    ls -1 "$OUT" 2>/dev/null | sed 's/^/    /'
}
trap cleanup EXIT INT TERM

# One question, one answer, both kept. Anything typed after y or n is
# kept too: a "y, but the title is truncated" is worth more than a y.
ask() {
    local answer
    echo ""
    read -r -p "  $1
  [y / n, and anything you want to add] > " answer
    printf '%s\n  -> %s\n\n' "$1" "${answer:-(no answer)}" >> "$ANSWERS"
}

# ---------------------------------------------------------------- reset
echo "==> resetting both ends"
pkill -f lunalux-pattern 2>/dev/null && echo "   stopped a pattern left running here"
stop_remote && echo "   stopped a viewer or wall left running there"
ssh "$HOST" "rm -rf $REMOTE_DIR && mkdir -p $REMOTE_DIR"

{
    echo "# LX-05 check, $STAMP"
    echo "# sender: $(hostname) on $IFACE; receiver: $HOST on $RIFACE"
    echo "# build on $HOST: $(ssh "$HOST" "$VIEWER --version" 2>/dev/null)"
    echo ""
} > "$ANSWERS"

echo "==> the machines"
ssh "$HOST" "$GUI"'
    echo "kernel: $(uname -r)"
    echo "desktop: $(gnome-shell --version 2>/dev/null) on ${XDG_SESSION_TYPE:-wayland}"
    echo "gpu: $(nvidia-smi --query-gpu=name,driver_version --format=csv,noheader 2>/dev/null || echo none)"
    echo "display mode: $(gdbus call --session --dest org.gnome.Mutter.DisplayConfig \
         --object-path /org/gnome/Mutter/DisplayConfig \
         --method org.gnome.Mutter.DisplayConfig.GetCurrentState 2>/dev/null \
         | grep -oE "[0-9]+x[0-9]+@[0-9.]+" | head -1)"' 2>&1 | tee "$OUT/machines.txt"

# ------------------------------------------------------------ the streams
echo ""
echo "==> sending two streams from $IFACE: bars 1080p60 and a grid 720p30"
"$PATTERN" bars --size 1920x1080 --rate 60 --moving --name "Bars" \
    --dest "$BARS" --iface "$IFACE" --sdp-out "$OUT/bars.sdp" \
    > "$OUT/sender-bars.log" 2>&1 &
"$PATTERN" grid --size 1280x720 --rate 30 --name "Grid" \
    --dest "$GRID" --iface "$IFACE" --sdp-out "$OUT/grid.sdp" \
    > "$OUT/sender-grid.log" 2>&1 &
sleep 3
for s in bars grid; do
    [ -s "$OUT/$s.sdp" ] || { echo "the $s sender did not start:"; cat "$OUT/sender-$s.log"; exit 1; }
done
scp -q "$OUT/bars.sdp" "$OUT/grid.sdp" "$HOST:$REMOTE_DIR/" || exit 1

# ------------------------------------------------- 1. the windowed viewer
echo ""
echo "==> 1/3  LunaLux Viewer, windowed, on $HOST's monitor"
ssh "$HOST" "$GUI
    nohup $VIEWER --sdp $REMOTE_DIR/bars.sdp --iface $RIFACE \
        --snapshot $REMOTE_DIR/1-viewer.png --snapshot-after 8 \
        > $REMOTE_DIR/1-viewer.log 2>&1 &" || exit 1
sleep 10
cat <<T

  On $HOST's screen there should be a normal window (NOT full screen).
    - A title bar, with the window's name and close / minimise buttons.
    - Drag a corner: it resizes, and the picture follows.
    - Moving bars, and the stats overlay top-left ('h' hides it).
    - In the dock (or Super to see Activities): the cat icon,
      named LunaLux Viewer, the same artwork as on the Mac.
T
ask "1a. A real window with a title bar, resizable?"
ask "1b. The overlay with its labels, and a moving picture?"
ask "1c. The cat icon for it in the dock / Activities?"
stop_remote
sleep 1

# ------------------------------------------------------- 2. the wall
echo ""
echo "==> 2/3  LunaLux Multiviewer, a 2x2 wall"
ssh "$HOST" "$GUI
    nohup $WALL --sdp $REMOTE_DIR/bars.sdp --sdp $REMOTE_DIR/grid.sdp \
        --iface $RIFACE --no-nmos \
        --snapshot $REMOTE_DIR/2-wall.png --snapshot-after 8 \
        > $REMOTE_DIR/2-wall.log 2>&1 &" || exit 1
sleep 10
cat <<T

  A window with four tiles:
    - top left: the bars; top right: the grid;
    - each with its label bar at the bottom-left of the tile;
    - the bottom two marked empty ("Tile 3 — empty", "Tile 4 — empty");
    - the same cat icon in the dock.
T
ask "2a. Four tiles, two pictures, labelled, two marked empty?"
ask "2b. Same window chrome and icon as the viewer?"
stop_remote
sleep 1

# ------------------------------------------------------- 3. the app grid
echo ""
echo "==> 3/3  the app grid"
cat <<T

  On $HOST: press the Super key and type  LunaLux .
    - LunaLux Viewer should be offered, with the cat icon.
    - Click it. This box has no device address configured, so it
      cannot pick a stream on its own. It should SAY so in a dialog,
      the way the Mac's double-clicked app does. Not silently nothing.
    - Click OK to dismiss it.
T
ask "3a. LunaLux Viewer in the app grid with the cat icon?"
ask "3b. Clicking it showed a dialog explaining there is no source yet?"

echo ""
echo "==> thank you. Your answers are in $ANSWERS"
