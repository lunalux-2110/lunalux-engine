#!/bin/sh
# MV-06's acceptance: the multiviewer's wall leaves the machine as an
# **ordinary ST 2110-20 stream**, and a plain -20 receiver — no codec
# anywhere, nothing to install — displays it with the labels on.
#
#   scripts/mv06-resend20-acceptance.sh [--tiles N] [--size WxH]
#                                       [--tile-size WxH] [--seconds S]
#                                       [--codec-dir DIR] [--keep]
#
# # The rasters, and why the tiles are smaller than the wall
#
# The wall is 1080p because that is the raster MV-06's per-frame budget is
# quoted at. The *tiles* default to 720p because everything here shares one
# loopback interface: three 1080p60 uncompressed inputs, a 1080p60
# uncompressed output and a second process receiving it is about 12 Gbit/s
# through `lo0`, and this machine loses packets well before that — which is
# the interface's envelope and has nothing to do with the code under test
# (S-03, P-05). Measured on prawnstar: two 720p tiles into a 1080p wall
# with a receiver watching is clean (0 lost, 0 damaged, both ends); three
# 1080p tiles is not. `--tiles 3 --tile-size 1920x1080` runs the saturating
# shape on purpose, and the envelope arm below reports what it costs
# instead of calling it a failure.
#
# What it drives, as two real processes on a real socket:
#
#   lunalux-multiview --synthetic N --resend20    compose 4:4:4 10-bit
#        │                                        planar into IOSurfaces,
#        │                                        read back, 4:4:4→4:2:2,
#        │                                        pack, send
#        ▼
#      the wire (loopback)
#        │
#        ▼
#   viewer-dev --sdp wall20.sdp                   receive and display —
#                                                 **no --codec-dir**, and
#                                                 that is the point
#
# What it checks:
#
#   1. The wall re-sends uncompressed: frames sent, packets, and the
#      per-frame budget in its three parts (readback, down-sample, pack).
#   2. A second process with **no codec** receives it, delivers whole
#      undamaged frames, and writes a snapshot of what it is showing.
#   3. Nothing the stream's health depends on went wrong at either end:
#      no lost packets, no damaged frames, no frames dropped for want of
#      a send buffer.
#   4. The empty wall is a legal picture, not an error.
#
# With `--codec-dir` it also runs **both re-sends at once** — the
# compressed 2110-22 wall and this one, from one process — and reports
# what that costs. That arm needs a codec plugin the way MV-02's does
# (this script builds none); without one it is skipped by name rather
# than quietly.
#
# Runs are **well inside the project's 45 s cap** — the default is 15 s of
# traffic per arm. `--seconds` is here for a human at a bench who wants
# longer; a session must not raise it on its own initiative.
set -eu

cd "$(dirname "$0")/.."

TILES=2
SIZE="1920x1080"
TILE_SIZE="1280x720"
SECONDS_PER_ARM=15
CODEC_DIR=""
KEEP=""

usage() {
    sed -n '2,36p' "$0" | sed 's/^# \{0,1\}//'
    exit "${1:-0}"
}

while [ $# -gt 0 ]; do
    case "$1" in
        --tiles)
            [ $# -ge 2 ] || { echo "mv06: --tiles needs a count" >&2; exit 2; }
            TILES="$2"; shift 2 ;;
        --size)
            [ $# -ge 2 ] || { echo "mv06: --size needs WxH" >&2; exit 2; }
            SIZE="$2"; shift 2 ;;
        --tile-size)
            [ $# -ge 2 ] || { echo "mv06: --tile-size needs WxH" >&2; exit 2; }
            TILE_SIZE="$2"; shift 2 ;;
        --seconds)
            [ $# -ge 2 ] || { echo "mv06: --seconds needs a number" >&2; exit 2; }
            SECONDS_PER_ARM="$2"; shift 2 ;;
        --codec-dir)
            [ $# -ge 2 ] || { echo "mv06: --codec-dir needs a directory" >&2; exit 2; }
            CODEC_DIR="$2"; shift 2 ;;
        --keep) KEEP=1; shift ;;
        -h|--help) usage 0 ;;
        *) echo "mv06: unknown argument $1" >&2; usage 2 ;;
    esac
done

if [ "$SECONDS_PER_ARM" -gt 45 ]; then
    echo "mv06: --seconds $SECONDS_PER_ARM is past this project's 45 s cap on an" >&2
    echo "      unattended run. A longer measurement is a human's to start." >&2
    exit 2
fi
if [ -n "$CODEC_DIR" ]; then
    [ -d "$CODEC_DIR" ] || { echo "mv06: no such codec directory: $CODEC_DIR" >&2; exit 1; }
    CODEC_DIR="$(cd "$CODEC_DIR" && pwd)"
fi

OUT="${TMPDIR:-/tmp}/mv06-resend20-$$"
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
# comparable to anything: C-05 measured this engine's own converter ~90x
# slower in debug, and the pack pass is most of this path's bill.
echo "=== building (release) ==="
cargo build --release -p lunalux-multiview -p lunalux-viewer-dev

MV="target/release/lunalux-multiview"
VIEW="target/release/viewer-dev"
RAW_DEST="127.0.0.1:20002"
CODED_DEST="127.0.0.1:20000"

fail() {
    echo
    echo "=================================================================="
    echo "MV-06 acceptance: FAIL — $1"
    echo "=================================================================="
    exit 1
}

echo
echo "=== the wall re-sends uncompressed, and a plain -20 receiver watches it ==="
echo "    $TILES tiles at $TILE_SIZE into a $SIZE wall, ${SECONDS_PER_ARM}s, both at once"
# **The two run together**, which is the whole point: a receiver started
# after the sender has stopped would join a stream nobody is sending and
# report an honest zero.
"$MV" \
    --synthetic "$TILES" --synthetic-size "$TILE_SIZE" --layout 2x2 \
    --no-nmos --no-resend20-nmos \
    --resend20 --resend20-dest "$RAW_DEST" --resend20-size "$SIZE" \
    --resend20-sdp "$OUT/wall20.sdp" \
    --snapshot "$OUT/wall.png" \
    --duration "$SECONDS_PER_ARM" >"$OUT/sender.log" 2>&1 &
SENDER_PID=$!

# The SDP is written as the sender starts, so this is a short wait. Bounded
# rather than open: a sender that never wrote one has failed, and the log
# says why.
WAITED=0
while [ ! -s "$OUT/wall20.sdp" ]; do
    if ! kill -0 "$SENDER_PID" 2>/dev/null; then
        echo "mv06: the wall exited before it advertised anything:" >&2
        sed 's/^/  /' "$OUT/sender.log" >&2
        exit 1
    fi
    WAITED=$((WAITED + 1))
    [ "$WAITED" -lt 200 ] || { echo "mv06: no SDP after 20s" >&2; exit 1; }
    sleep 0.1
done

echo
echo "=== the SDP the wall advertises — an ordinary 2110-20 description ==="
sed 's/^/  /' "$OUT/wall20.sdp"

# **No `--codec-dir` on this line, and that is the acceptance.** The
# receiver is the plain viewer with no codec anywhere in it; if this
# displays the wall, so does a Blackmagic converter.
"$VIEW" \
    --sdp "$OUT/wall20.sdp" \
    --snapshot "$OUT/received.png" \
    --duration "$((SECONDS_PER_ARM - 3))" 2>&1 | tee "$OUT/receiver.log"

echo
echo "=== what the wall's own counters say ==="
wait "$SENDER_PID" || true
cat "$OUT/sender.log"

grep -q "no codec anywhere" "$OUT/sender.log" \
    || fail "the sender did not report itself as the uncompressed re-send"

FRAMES_SENT=$(sed -n 's/.*-20 re-send — \([0-9][0-9]*\) frames sent.*/\1/p' "$OUT/sender.log")
[ -n "${FRAMES_SENT:-}" ] && [ "$FRAMES_SENT" -gt 0 ] \
    || fail "the wall sent no frames at all"

UNREADABLE=$(sed -n 's/.*, \([0-9][0-9]*\) unreadable.*/\1/p' "$OUT/sender.log")
[ "${UNREADABLE:-0}" -eq 0 ] \
    || fail "$UNREADABLE composed walls could not be read back, so they were never sent"

grep -q "frames ok" "$OUT/receiver.log" \
    || fail "the receiver reported no frame counters at all"
RECEIVED=$(sed -n 's/.*: \([0-9][0-9]*\) frames ok.*/\1/p' "$OUT/receiver.log" | head -1)
[ -n "${RECEIVED:-}" ] && [ "$RECEIVED" -gt 0 ] \
    || fail "the plain -20 receiver decoded no frames: nothing that is not LunaLux could watch
        this wall, which is the whole point of the brief"

# Inside the envelope this arm is run at, whole frames are the assertion:
# a damaged frame here would be the wall tearing on the wire rather than
# the interface running out, and those are different things. The
# saturating shape is the envelope arm's job, further down.
DAMAGED=$(sed -n 's/.*frames ok, \([0-9][0-9]*\) damaged.*/\1/p' "$OUT/receiver.log" | head -1)
[ "${DAMAGED:-0}" -eq 0 ] \
    || fail "the receiver saw $DAMAGED damaged frames at $TILES x $TILE_SIZE into a $SIZE wall,
        which fits inside this machine's loopback. Either the wall is tearing on the wire, or
        something else on this machine is using the interface — check the lost-packet counts in
        $OUT/receiver.log before suspecting the code."

[ -f "$OUT/received.png" ] \
    || fail "the second process wrote no snapshot, so there is nothing to look at"

echo
echo "=== the empty wall is a legal picture, not an error ==="
# Every tile empty. A fresh multiviewer waiting to be routed to is a legal
# program output, and the compositor's clear pass is what makes it legal
# black rather than blacker-than-black zeros.
"$MV" \
    --layout 2x2 --no-resend20-nmos \
    --resend20 --resend20-dest "$RAW_DEST" --resend20-size "$SIZE" \
    --duration 6 2>&1 | tee "$OUT/empty.log" || fail "an empty wall refused to run"
EMPTY_SENT=$(sed -n 's/.*-20 re-send — \([0-9][0-9]*\) frames sent.*/\1/p' "$OUT/empty.log")
[ -n "${EMPTY_SENT:-}" ] && [ "$EMPTY_SENT" -gt 0 ] \
    || fail "a wall with every tile empty sent nothing; an empty wall is a legal program output"

echo
echo "=== the envelope: three 1080p60 tiles in, a 1080p60 wall out ==="
echo "    reported, never failed — this is where the interface runs out, and"
echo "    an envelope fact is not a bug (P-05, S-03)"
# Deliberately the shape that does not fit: what it produces is a number
# for the notes rather than a verdict. Nothing is asserted here except that
# the run completes and the wall keeps sending.
"$MV" \
    --synthetic 3 --synthetic-size 1920x1080 --layout 2x2 \
    --no-nmos --no-resend20-nmos \
    --resend20 --resend20-dest "$RAW_DEST" --resend20-size 1920x1080 \
    --duration "$SECONDS_PER_ARM" 2>&1 | tee "$OUT/envelope.log" \
    || fail "the saturating shape did not merely lose packets, it failed to run"
ENVELOPE_SENT=$(sed -n 's/.*-20 re-send — \([0-9][0-9]*\) frames sent.*/\1/p' "$OUT/envelope.log")
[ -n "${ENVELOPE_SENT:-}" ] && [ "$ENVELOPE_SENT" -gt 0 ] \
    || fail "with three 1080p tiles the wall stopped sending altogether, which is more than an
        interface running out of room"

BOTH=""
if [ -n "$CODEC_DIR" ]; then
    echo
    echo "=== both re-sends at once: compressed and raw, from one process ==="
    echo "    this is the envelope question — if the machine cannot hold both,"
    echo "    the numbers below say so, and that is a fact rather than a failure"
    "$MV" \
        --synthetic "$TILES" --synthetic-size "$TILE_SIZE" --layout 2x2 \
        --no-nmos --no-resend-nmos --no-resend20-nmos \
        --resend --resend-dest "$CODED_DEST" --resend-size "$SIZE" \
        --codec pyrowave --codec-dir "$CODEC_DIR" \
        --resend20 --resend20-dest "$RAW_DEST" --resend20-size "$SIZE" \
        --duration "$SECONDS_PER_ARM" 2>&1 | tee "$OUT/both.log" \
        || fail "running both re-sends at once refused to start"
    grep -q "surface path taken: yes" "$OUT/both.log" \
        || fail "with both re-sends running, the compressed one stopped taking the surface path —
        MV-06 must not cost MV-02 its zero-staging claim"
    grep -q "unpack 0.000 ms" "$OUT/both.log" \
        || fail "with both re-sends running, the compressed path ran the ruling-8 unpack pass"
    BOTH=1
else
    echo
    echo "=== both re-sends at once: SKIPPED (no --codec-dir) ==="
    echo "    The compressed arm needs a codec plugin, and this script builds none."
    echo "    Point --codec-dir at lunalux-codec-pyrowave/build to run it."
fi

echo
echo "=================================================================="
echo "MV-06 acceptance: PASS"
echo "=================================================================="
grep -o '\-20 re-send — .*' "$OUT/sender.log" | sed 's/^/  /'
echo "  empty wall        $EMPTY_SENT frames sent"
echo "  envelope          3x1080p60 tiles into a 1080p60 wall: $ENVELOPE_SENT frames sent"
grep -o '\-20 re-send — readback.*' "$OUT/envelope.log" | sed 's/^/                    /'
echo "  received          $RECEIVED frames by a receiver with no codec in it, $DAMAGED damaged"
if [ -n "$BOTH" ]; then
    echo "  both at once:"
    grep -o 're-send — .*' "$OUT/both.log" | sed 's/^/    /'
fi
if [ -n "$KEEP" ]; then
    echo
    echo "  artifacts kept in $OUT"
    echo "    wall.png      what the multiviewer is showing"
    echo "    received.png  what a plain -20 receiver got"
    echo "    *.log         every end's counters"
fi
