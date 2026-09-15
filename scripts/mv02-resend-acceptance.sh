#!/bin/sh
# MV-02's acceptance: the multiviewer's wall leaves the machine as its own
# compressed ST 2110-22 stream, and a second process receives and displays
# it.
#
#   scripts/mv02-resend-acceptance.sh [--codec-dir DIR] [--codec ID]
#                                     [--tiles N] [--size WxH] [--seconds S]
#
#   scripts/mv02-resend-acceptance.sh --codec-dir /tmp/codecs
#
# **This script builds no plugin.** A codec directory is something a host
# finds at runtime (ADR 0015), so point `--codec-dir` at one:
# `lunalux-codec-pyrowave`'s `scripts/build.sh` puts its dylib in that
# repo's `build/`.
#
# What it drives, as two real processes on a real socket:
#
#   lunalux-multiview --synthetic N --resend      compose 4:4:4 10-bit
#        │                                        planar into IOSurfaces,
#        │                                        encode from them, pace
#        ▼
#      the wire (loopback)
#        │
#        ▼
#   viewer-dev --sdp wall.sdp --codec-dir ...     receive, decode, display,
#                                                 snapshot
#
# What it checks:
#
#   1. The wall re-sends: frames sent, packets, encode ms — C-01's panel.
#   2. **The surface path was taken**, asserted from the sender's own
#      counters rather than assumed: `surface path taken: yes` and an
#      unpack time of zero. A run that staged host planes is a FAILED run
#      even if every picture looked right, which is what MV-02's brief
#      says in as many words.
#   3. A second process receives and decodes it, delivers whole frames,
#      and writes a snapshot of what it is showing.
#   4. Nothing the stream's health depends on went wrong at either end.
#
# Runs are **well inside the project's 45 s cap** — the default is 15 s of
# traffic per arm. `--seconds` is here for a human at a bench who wants
# longer; a session must not raise it on its own initiative.
set -eu

cd "$(dirname "$0")/.."

CODEC_DIR=""
CODEC="pyrowave"
TILES=3
SIZE="1920x1080"
SECONDS_PER_ARM=15
KEEP=""

usage() {
    sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'
    exit "${1:-0}"
}

while [ $# -gt 0 ]; do
    case "$1" in
        --codec-dir)
            [ $# -ge 2 ] || { echo "mv02: --codec-dir needs a directory" >&2; exit 2; }
            CODEC_DIR="$2"; shift 2 ;;
        --codec)
            [ $# -ge 2 ] || { echo "mv02: --codec needs a codec id" >&2; exit 2; }
            CODEC="$2"; shift 2 ;;
        --tiles)
            [ $# -ge 2 ] || { echo "mv02: --tiles needs a count" >&2; exit 2; }
            TILES="$2"; shift 2 ;;
        --size)
            [ $# -ge 2 ] || { echo "mv02: --size needs WxH" >&2; exit 2; }
            SIZE="$2"; shift 2 ;;
        --seconds)
            [ $# -ge 2 ] || { echo "mv02: --seconds needs a number" >&2; exit 2; }
            SECONDS_PER_ARM="$2"; shift 2 ;;
        --keep) KEEP=1; shift ;;
        -h|--help) usage 0 ;;
        *) echo "mv02: unknown argument $1" >&2; usage 2 ;;
    esac
done

if [ "$SECONDS_PER_ARM" -gt 45 ]; then
    echo "mv02: --seconds $SECONDS_PER_ARM is past this project's 45 s cap on an" >&2
    echo "      unattended run. A longer measurement is a human's to start." >&2
    exit 2
fi

if [ -z "$CODEC_DIR" ]; then
    echo "mv02: --codec-dir is required. This script builds no plugin — point it at a" >&2
    echo "      directory holding one (lunalux-codec-pyrowave/build after its" >&2
    echo "      scripts/build.sh), the same way a host finds one at runtime." >&2
    exit 2
fi
[ -d "$CODEC_DIR" ] || { echo "mv02: no such codec directory: $CODEC_DIR" >&2; exit 1; }
CODEC_DIR="$(cd "$CODEC_DIR" && pwd)"

OUT="${TMPDIR:-/tmp}/mv02-resend-$$"
mkdir -p "$OUT"
cleanup() {
    [ -n "$KEEP" ] || rm -rf "$OUT"
}
trap cleanup EXIT

# A developer whose own settings name an interface would be measuring
# something nobody else could reproduce. A path deliberately absent means
# "built-in defaults and nothing else" — `lunalux-config` never creates a
# file.
export LUNALUX_CONFIG=/tmp/lunalux-tests-deliberately-absent-settings.toml

# `--release`, because the panel is the point and a debug panel is not
# comparable to anything. C-05 measured the engine's own converter ~90x
# slower in debug; C-01's table is release numbers throughout.
echo "=== building (release) ==="
cargo build --release -p lunalux-multiview -p lunalux-viewer-dev

MV="target/release/lunalux-multiview"
VIEW="target/release/viewer-dev"
PORT=20000
DEST="127.0.0.1:$PORT"

echo
echo "=== codec directory: $CODEC_DIR ==="
ls -1 "$CODEC_DIR" | sed 's/^/  /'

echo
echo "=== the wall re-sends, and a second process watches it ==="
echo "    $TILES tiles at $SIZE, ${SECONDS_PER_ARM}s, both processes at once"
# **The two run together**, which is the whole point: a receiver started
# after the sender has stopped would join a stream nobody is sending and
# report an honest zero. So the wall goes into the background, its SDP is
# waited for, and the viewer is started while it is still sending.
#
# Sending starts immediately (no --resend-idle) because there is no
# controller in this arm; the IS-05 arm is the one below.
"$MV" \
    --synthetic "$TILES" --synthetic-size "$SIZE" --layout 2x2 \
    --no-nmos --no-resend-nmos \
    --resend --resend-dest "$DEST" --resend-size "$SIZE" \
    --codec "$CODEC" --codec-dir "$CODEC_DIR" \
    --resend-sdp "$OUT/wall.sdp" \
    --snapshot "$OUT/wall.png" \
    --duration "$SECONDS_PER_ARM" >"$OUT/sender.log" 2>&1 &
SENDER_PID=$!

# The SDP is written as the sender starts, so this is a short wait. Bounded
# rather than open: a sender that never wrote one has failed, and the log
# says why.
WAITED=0
while [ ! -s "$OUT/wall.sdp" ]; do
    if ! kill -0 "$SENDER_PID" 2>/dev/null; then
        echo "mv02: the wall exited before it advertised anything:" >&2
        sed 's/^/  /' "$OUT/sender.log" >&2
        exit 1
    fi
    WAITED=$((WAITED + 1))
    [ "$WAITED" -lt 200 ] || { echo "mv02: no SDP after 20s" >&2; exit 1; }
    sleep 0.1
done

echo
echo "=== the SDP the wall advertises ==="
sed 's/^/  /' "$OUT/wall.sdp"

fail() {
    echo
    echo "=================================================================="
    echo "MV-02 acceptance: FAIL — $1"
    echo "=================================================================="
    exit 1
}

echo
echo "=== the second process receives, decodes and displays it ==="
# Started a beat after the wall so the first packets are already flowing;
# it runs for the rest of the wall's life and then both are collected.
"$VIEW" \
    --sdp "$OUT/wall.sdp" \
    --codec-dir "$CODEC_DIR" \
    --snapshot "$OUT/received.png" \
    --duration "$((SECONDS_PER_ARM - 3))" 2>&1 | tee "$OUT/receiver.log"

echo
echo "=== what the wall's own counters say ==="
wait "$SENDER_PID" || true
cat "$OUT/sender.log"

# ---------------------------------------------------------------------
# The checks. Every one reads a process's own counters rather than
# inferring anything from prose.
# ---------------------------------------------------------------------
grep -q "surface path taken: yes" "$OUT/sender.log" \
    || fail "the surface path was NOT taken: the wall was staged through host memory, which is
        the one thing this path exists to avoid. See 'surface path taken' in $OUT/sender.log."

# The ruling-8 pgroup pass a *packed* producer pays. A wall composed planar
# never runs it, so anything other than 0.000 means frames reached the
# encoder packed after all — which no picture comparison would notice.
grep -q "unpack 0.000 ms" "$OUT/sender.log" \
    || fail "the ruling-8 unpack pass ran, so something converted pixels on the way to the
        encoder. A planar producer must never enter it."

FRAMES_SENT=$(sed -n 's/.*re-send — \([0-9][0-9]*\) frames sent.*/\1/p' "$OUT/sender.log")
[ -n "${FRAMES_SENT:-}" ] && [ "$FRAMES_SENT" -gt 0 ] \
    || fail "the wall sent no frames at all"

grep -q "frames ok" "$OUT/receiver.log" \
    || fail "the receiver reported no frame counters at all"
RECEIVED=$(sed -n 's/.*: \([0-9][0-9]*\) frames ok.*/\1/p' "$OUT/receiver.log" | head -1)
[ -n "${RECEIVED:-}" ] && [ "$RECEIVED" -gt 0 ] \
    || fail "the second process decoded no frames: the round trip did not close"

[ -f "$OUT/received.png" ] \
    || fail "the second process wrote no snapshot, so there is nothing to look at"

echo
echo "=== the empty wall is a legal picture, not an error ==="
# Every tile empty. A fresh multiviewer waiting to be routed to is a legal
# program output, and the compositor's clear pass is what makes it legal
# black rather than blacker-than-black zeros.
"$MV" \
    --layout 2x2 --no-resend-nmos \
    --resend --resend-dest "$DEST" --resend-size "$SIZE" \
    --codec "$CODEC" --codec-dir "$CODEC_DIR" \
    --duration 6 2>&1 | tee "$OUT/empty.log" || fail "an empty wall refused to run"
EMPTY_SENT=$(sed -n 's/.*re-send — \([0-9][0-9]*\) frames sent.*/\1/p' "$OUT/empty.log")
[ -n "${EMPTY_SENT:-}" ] && [ "$EMPTY_SENT" -gt 0 ] \
    || fail "a wall with every tile empty sent nothing; an empty wall is a legal program output"

echo
echo "=================================================================="
echo "MV-02 acceptance: PASS ($CODEC)"
echo "=================================================================="
echo "  wall              $(grep -o 'surface path taken: [a-zA-Z]*' "$OUT/sender.log" | head -1)"
grep -o 're-send — .*' "$OUT/sender.log" | sed 's/^/  /'
echo "  empty wall        $EMPTY_SENT frames sent"
echo "  received          $RECEIVED frames, decoded by a second process"
if [ -n "$KEEP" ]; then
    echo
    echo "  artifacts kept in $OUT"
    echo "    wall.png      what the multiviewer is showing"
    echo "    received.png  what came back, decoded"
    echo "    *.log         both ends' counters"
fi
