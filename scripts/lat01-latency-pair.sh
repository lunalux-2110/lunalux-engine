#!/bin/sh
# LAT-01: see a codec's delay — the same frames raw beside compressed, in
# one wall, with a pattern whose offset you can read.
#
#   scripts/lat01-latency-pair.sh --codec-dir DIR [--difference]
#                                 [--codec ID] [--size WxH] [--rate FPS]
#                                 [--bpp BPP] [--iface IF]
#                                 [--pattern NAME | --image PNG]
#                                 [--dest ADDR:PORT] [--codec-dest ADDR:PORT]
#                                 [--seconds S] [--snapshot-after S]
#
#   scripts/lat01-latency-pair.sh --codec-dir ../lunalux-codec-pyrowave/build
#   scripts/lat01-latency-pair.sh --codec-dir ../lunalux-codec-pyrowave/build \
#                                 --difference --image detail.png --bpp 1
#
# Runs two processes on this machine:
#
#   lunalux-pattern latency --codec pyrowave
#       one frame loop, every frame to two senders:
#         raw ST 2110-20  ──▶ the left tile
#         ST 2110-22      ──▶ the right tile, decoded in the wall
#   lunalux-multiview --layout latency-pair
#
# How to read it: the two tiles show the same frames. Subtract the right
# tile's counter from the left one's, and count the ruler steps between the
# two bars. The two numbers must agree. That number of frames is the
# compressed path's delay.
#
# --difference (MV-32) looks at quality instead. The wall is one
# difference tile: raw to its A, compressed to its B. Mid-grey is where
# the codec kept the picture; its corner reads the PSNR. MENU sets the
# gain. The pattern is `gradient` unless told: a moving picture, matched
# by RTP timestamp. --image sends a still of your own (MV-12's hard frame
# is fixtures/validation/mv-12-20260929/make-detail.py).
#
# Everything lands in fixtures/validation/lat-01-<timestamp>/: both SDPs,
# both processes' logs, a snapshot of the wall, the snapshot's machine
# reading, and a README with your own reading in it (the script asks for it
# when the wall closes).
#
# With no --seconds the wall runs until you close its window. That is a
# human's look and has no cap. An unattended run (no terminal to answer the
# questions) must give --seconds, 45 or less, per the project's bench rule.
set -eu

cd "$(dirname "$0")/.."

CODEC_DIR=""
CODEC="pyrowave"
SIZE="1920x1080"
RATE=60
BPP=4
IFACE=""
DEST="127.0.0.1:20400"
CODEC_DEST=""
SECONDS_TO_RUN=""
SNAPSHOT_AFTER=10
LOOK="latency"
PATTERN_NAME=""
IMAGE=""

usage() {
    sed -n '2,44p' "$0" | sed 's/^# \{0,1\}//'
    exit "${1:-0}"
}

need() {
    [ "$2" -ge 2 ] || { echo "lat01: $1 needs a value" >&2; exit 2; }
}

while [ $# -gt 0 ]; do
    case "$1" in
        --codec-dir) need "$1" $#; CODEC_DIR="$2"; shift 2 ;;
        --codec) need "$1" $#; CODEC="$2"; shift 2 ;;
        --size) need "$1" $#; SIZE="$2"; shift 2 ;;
        --rate) need "$1" $#; RATE="$2"; shift 2 ;;
        --bpp) need "$1" $#; BPP="$2"; shift 2 ;;
        --iface) need "$1" $#; IFACE="$2"; shift 2 ;;
        --dest) need "$1" $#; DEST="$2"; shift 2 ;;
        --codec-dest) need "$1" $#; CODEC_DEST="$2"; shift 2 ;;
        --seconds) need "$1" $#; SECONDS_TO_RUN="$2"; shift 2 ;;
        --snapshot-after) need "$1" $#; SNAPSHOT_AFTER="$2"; shift 2 ;;
        --difference) LOOK="difference"; shift ;;
        --pattern) need "$1" $#; PATTERN_NAME="$2"; shift 2 ;;
        --image) need "$1" $#; IMAGE="$2"; shift 2 ;;
        -h|--help) usage 0 ;;
        *) echo "lat01: unknown argument $1" >&2; usage 2 ;;
    esac
done

if [ -z "$CODEC_DIR" ]; then
    echo "lat01: --codec-dir is required. This script builds no plugin — point it at" >&2
    echo "       a directory holding one (lunalux-codec-pyrowave/build after its" >&2
    echo "       scripts/build.sh)." >&2
    exit 2
fi
[ -d "$CODEC_DIR" ] || { echo "lat01: no such codec directory: $CODEC_DIR" >&2; exit 1; }
CODEC_DIR="$(cd "$CODEC_DIR" && pwd)"

# What is sent: an image, a named pattern, or each look's own.
if [ -n "$IMAGE" ]; then
    [ -z "$PATTERN_NAME" ] || { echo "lat01: --pattern or --image, not both" >&2; exit 2; }
    [ -f "$IMAGE" ] || { echo "lat01: no such image: $IMAGE" >&2; exit 1; }
    IMAGE="$(cd "$(dirname "$IMAGE")" && pwd)/$(basename "$IMAGE")"
    PATTERN_ARGS="image $IMAGE"
    PATTERN_NAME="image $(basename "$IMAGE")"
else
    if [ -z "$PATTERN_NAME" ]; then
        if [ "$LOOK" = "difference" ]; then PATTERN_NAME="gradient"; else PATTERN_NAME="latency"; fi
    fi
    PATTERN_ARGS="$PATTERN_NAME"
fi

# A person at a terminal can look for as long as they like. Anything else
# is an agent, and agents get 45 seconds.
if [ -t 0 ]; then
    INTERACTIVE=1
else
    INTERACTIVE=""
    if [ -z "$SECONDS_TO_RUN" ] || [ "$SECONDS_TO_RUN" -gt 45 ]; then
        echo "lat01: an unattended run needs --seconds of 45 or less (the project's bench" >&2
        echo "       rule). A longer look is a person's, from a terminal." >&2
        exit 2
    fi
fi

# The compressed stream's own address: beside the raw one unless told.
if [ -z "$CODEC_DEST" ]; then
    HOST="${DEST%:*}"
    PORT="${DEST##*:}"
    CODEC_DEST="$HOST:$((PORT + 4))"
fi

# Built-in defaults and the command line, nothing else: this machine's own
# settings (its interface, its send range) would make a run nobody could
# reproduce from the README. `lunalux-config` never creates this file.
export LUNALUX_CONFIG=/tmp/lunalux-tests-deliberately-absent-settings.toml

STAMP="$(date +%Y%m%d-%H%M%S)"
if [ "$LOOK" = "difference" ]; then
    OUT="fixtures/validation/mv-32-difference-$STAMP"
else
    OUT="fixtures/validation/lat-01-$STAMP"
fi
mkdir -p "$OUT"

echo "=== building (release) ==="
# Release, because the codec's timing is part of what is being looked at
# and a debug encoder is not the encoder anyone will ship.
cargo build --release -p lunalux-pattern -p lunalux-multiview
PATTERN="target/release/lunalux-pattern"
WALL="target/release/lunalux-multiview"

IFACE_ARGS=""
[ -n "$IFACE" ] && IFACE_ARGS="--iface $IFACE"

DURATION_ARGS=""
[ -n "$SECONDS_TO_RUN" ] && DURATION_ARGS="--duration $((SECONDS_TO_RUN + 5))"

# An image is its own size.
SIZE_ARGS="--size $SIZE"
[ -n "$IMAGE" ] && SIZE_ARGS=""

echo
echo "=== the pattern: $PATTERN_NAME, $SIZE@$RATE, raw to $DEST, $CODEC to $CODEC_DEST ==="
# shellcheck disable=SC2086  # the *_ARGS are deliberately word-split
"$PATTERN" $PATTERN_ARGS \
    $SIZE_ARGS --rate "$RATE" \
    --dest "$DEST" --codec-dest "$CODEC_DEST" \
    --codec "$CODEC" --codec-dir "$CODEC_DIR" --codec-bpp "$BPP" \
    --sdp-out "$OUT/raw.sdp" --codec-sdp-out "$OUT/coded.sdp" \
    --overlay off \
    $IFACE_ARGS $DURATION_ARGS \
    >"$OUT/pattern.log" 2>&1 &
PATTERN_PID=$!
stop_pattern() {
    kill "$PATTERN_PID" 2>/dev/null || true
    wait "$PATTERN_PID" 2>/dev/null || true
}
trap stop_pattern EXIT

WAITED=0
while [ ! -s "$OUT/raw.sdp" ] || [ ! -s "$OUT/coded.sdp" ]; do
    if ! kill -0 "$PATTERN_PID" 2>/dev/null; then
        echo "lat01: the pattern stopped before it started sending:" >&2
        sed 's/^/  /' "$OUT/pattern.log" >&2
        exit 1
    fi
    WAITED=$((WAITED + 1))
    [ "$WAITED" -lt 200 ] || { echo "lat01: no SDPs after 20 s" >&2; exit 1; }
    sleep 0.1
done
sed 's/^/  /' "$OUT/pattern.log" | grep "pattern:" || true

echo
if [ "$LOOK" = "difference" ]; then
    echo "=== the wall: one difference tile, raw to A, $CODEC to B ==="
    WALL_LAYOUT="difference"
    WALL_TILES="--tile diff/a=$OUT/raw.sdp --tile diff/b=$OUT/coded.sdp"
    if [ -n "$INTERACTIVE" ]; then
        echo "  Mid-grey is where the codec kept the picture. Structure is where"
        echo "  it spent or lost bits. The corner reads the PSNR. MENU sets the"
        echo "  gain. Close the window when you are done."
    fi
else
    echo "=== the wall: raw on the left, $CODEC on the right ==="
    WALL_LAYOUT="latency-pair"
    WALL_TILES="--tile raw=$OUT/raw.sdp --tile coded=$OUT/coded.sdp"
    if [ -n "$INTERACTIVE" ]; then
        echo "  Read the delay: left counter minus right counter, and the ruler"
        echo "  steps between the two bars. They must agree. Watch that it stays"
        echo "  the same. Close the window when you are done."
    fi
fi
WALL_DURATION=""
[ -n "$SECONDS_TO_RUN" ] && WALL_DURATION="--duration $SECONDS_TO_RUN"
# shellcheck disable=SC2086
"$WALL" --layout "$WALL_LAYOUT" \
    $WALL_TILES \
    --codec-dir "$CODEC_DIR" --no-nmos \
    --snapshot "$OUT/wall.png" --snapshot-after "$SNAPSHOT_AFTER" \
    $IFACE_ARGS $WALL_DURATION \
    >"$OUT/wall.log" 2>&1 || echo "lat01: the wall exited with an error; see $OUT/wall.log" >&2

stop_pattern
trap - EXIT

HOSTNAME_NOW="$(hostname -s 2>/dev/null || hostname)"

# The difference look reads its own figure: the wall says it in its log.
if [ "$LOOK" = "difference" ]; then
    SAID="$(grep "difference tile" "$OUT/wall.log" 2>/dev/null | sed 's/^lunalux-view: //' || true)"
    LAST="$(printf '%s\n' "$SAID" | grep "PSNR Y" | tail -n 1 | sed 's/.*\(PSNR Y .*\)$/\1/')"
    echo
    echo "=== what the difference tile said ==="
    printf '%s\n' "${SAID:-(nothing — see $OUT/wall.log)}" | sed 's/^/  /'
    SEEN=""
    NOTES=""
    if [ -n "$INTERACTIVE" ]; then
        echo
        echo "=== your reading ==="
        printf "What did the grey show? (where the codec spent bits, enter to skip): "
        read -r SEEN
        printf "Anything else (enter to skip): "
        read -r NOTES
    fi
    cat >"$OUT/README.md" <<EOF
# MV-32 — $CODEC at $BPP bpp, its difference from the raw stream ($STAMP)

Machine: $HOSTNAME_NOW. Pattern \`$PATTERN_NAME\` at $RATE fps, raw ST 2110-20 to
\`$DEST\` (the difference tile's A), $CODEC at $BPP bpp to \`$CODEC_DEST\` (its B)${IFACE:+ on \`$IFACE\`}.
Wall: \`lunalux-multiview --layout difference\`: one tile, A − B, mid-grey where they agree.

| | |
|---|---|
| **last PSNR the tile said** | **${LAST:-—}** |
| what the grey showed, by eye | ${SEEN:-—} |

${NOTES:+Notes: $NOTES}

## What the tile said, as it said it

\`\`\`
${SAID:-(nothing)}
\`\`\`

## Files

| file | what it is |
|---|---|
| \`raw.sdp\`, \`coded.sdp\` | A and B, as the wall received them |
| \`pattern.log\` | the sender: both streams' stats, once a second |
| \`wall.log\` | the multiviewer |
| \`wall.png\` | the wall, as shown, $SNAPSHOT_AFTER s in |
EOF
    echo
    echo "=== written: $OUT ==="
    exit 0
fi

echo
echo "=== the snapshot, read by machine ==="
if [ -s "$OUT/wall.png" ]; then
    python3 scripts/lat01-read-wall.py "$OUT/wall.png" | tee "$OUT/machine-read.txt" || true
else
    echo "no snapshot (the wall closed before $SNAPSHOT_AFTER s?)" | tee "$OUT/machine-read.txt"
fi

# The two senders' last stats lines: whether the pair stayed aligned at the
# source is the first thing to check before believing any reading.
SLIPPED="no"
# Every warning but the real-time priority notice (LX-14) is a slip.
grep "WARNING" "$OUT/pattern.log" | grep -v -q "runs at ordinary priority" && SLIPPED="YES — see pattern.log"

READ_FRAMES="(pending — not read by a person)"
READ_STEPS=""
STEADY=""
NOTES=""
if [ -n "$INTERACTIVE" ]; then
    echo
    echo "=== your reading ==="
    printf "Frames the compressed tile was behind (left counter minus right): "
    read -r READ_FRAMES
    printf "Ruler steps between the two bars: "
    read -r READ_STEPS
    printf "Did it stay the same for the whole look? (yes/no): "
    read -r STEADY
    printf "Anything else you saw (enter to skip): "
    read -r NOTES
fi

cat >"$OUT/README.md" <<EOF
# LAT-01 — $CODEC path latency, raw beside compressed ($STAMP)

Machine: $HOSTNAME_NOW. Pattern \`latency\` at $SIZE@$RATE, raw ST 2110-20 to
\`$DEST\`, $CODEC at $BPP bpp to \`$CODEC_DEST\`${IFACE:+ on \`$IFACE\`}.
Wall: \`lunalux-multiview --layout latency-pair\`, raw left, compressed right.

## The reading

| | |
|---|---|
| **frames behind, read by eye (counter difference)** | **$READ_FRAMES** |
| ruler steps between the bars | ${READ_STEPS:-—} |
| steady over the look | ${STEADY:-—} |
| machine read of the snapshot | $(grep '^frames_behind=' "$OUT/machine-read.txt" 2>/dev/null | cut -d= -f2 || echo —) frame(s) |
| the pair slipped at the source | $SLIPPED |

${NOTES:+Notes: $NOTES}

## The wall's own count of how steadily each tile was shown

A tile that repeats a frame on one refresh and skips one on the next is
momentarily one frame further behind, then back. Steady delay is these two
numbers staying small; a creeping one is them not pairing up.

\`\`\`
$(grep " shown " "$OUT/wall.log" 2>/dev/null | sed 's/^lunalux-multiview: //' || echo "(no count in wall.log)")
\`\`\`

## What the number is

Both streams carry frame N in grid slot N (the pattern hands every frame to
both senders, and says so if that ever stops being true). So the offset
between the tiles is what the compressed path costs *after the source*:
reassembly to a whole coded frame, decode, and display. The encode happens
inside the sender's one-frame lookahead and is not in this number unless it
overruns a frame period, which the pattern reports as slipped slots.

## Files

| file | what it is |
|---|---|
| \`raw.sdp\`, \`coded.sdp\` | the two streams as the wall received them |
| \`pattern.log\` | the sender: both streams' stats, once a second. Send errors (errno 61) in its first second or two are the wall not listening yet, not loss |
| \`wall.log\` | the multiviewer |
| \`wall.png\` | the wall, as shown, $SNAPSHOT_AFTER s in |
| \`machine-read.txt\` | \`scripts/lat01-read-wall.py wall.png\` |
EOF

echo
echo "=== written: $OUT ==="
sed 's/^/  /' "$OUT/README.md" | sed -n '1,16p'
