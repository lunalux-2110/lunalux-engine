#!/bin/sh
# MV-32: a difference tile fed by two senders of one source — the case
# its frames are matched by picture for, because two senders never stamp
# a frame alike.
#
#   scripts/mv32-two-senders.sh --codec-dir DIR [--bpp BPP] [--seconds S]
#                               [--pattern NAME | --image PNG] [--iface IF]
#
# Three processes on this machine, all loopback, none on NMOS:
#
#   lunalux-pattern gradient              ──▶ wall 1's one tile
#   lunalux-multiview (wall 1, headless)  its two outputs, two senders:
#        uncompressed ST 2110-20          ──▶ wall 2's difference tile, A
#        PyroWave ST 2110-22              ──▶ wall 2's difference tile, B
#   lunalux-multiview --layout difference (wall 2)
#
# Wall 2's log says how A and B were matched and the PSNR. An unattended
# run is capped at 45 s, the project's bench rule.
set -eu

cd "$(dirname "$0")/.."

CODEC_DIR=""
BPP=1
SECONDS_TO_RUN=25
PATTERN_ARGS="gradient --size 1920x1080"
IFACE=""

need() {
    [ "$2" -ge 2 ] || { echo "mv32: $1 needs a value" >&2; exit 2; }
}

while [ $# -gt 0 ]; do
    case "$1" in
        --codec-dir) need "$1" $#; CODEC_DIR="$2"; shift 2 ;;
        --bpp) need "$1" $#; BPP="$2"; shift 2 ;;
        --seconds) need "$1" $#; SECONDS_TO_RUN="$2"; shift 2 ;;
        --pattern) need "$1" $#; PATTERN_ARGS="$2 --size 1920x1080"; shift 2 ;;
        --image) need "$1" $#; PATTERN_ARGS="image $(cd "$(dirname "$2")" && pwd)/$(basename "$2")"; shift 2 ;;
        --iface) need "$1" $#; IFACE="$2"; shift 2 ;;
        -h|--help) sed -n '2,19p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "mv32: unknown argument $1" >&2; exit 2 ;;
    esac
done

[ -n "$CODEC_DIR" ] || { echo "mv32: --codec-dir is required" >&2; exit 2; }
[ -d "$CODEC_DIR" ] || { echo "mv32: no such codec directory: $CODEC_DIR" >&2; exit 1; }
CODEC_DIR="$(cd "$CODEC_DIR" && pwd)"
[ "$SECONDS_TO_RUN" -le 45 ] || { echo "mv32: 45 seconds at most (the bench rule)" >&2; exit 2; }

export LUNALUX_CONFIG=/tmp/lunalux-tests-deliberately-absent-settings.toml
STAMP="$(date +%Y%m%d-%H%M%S)"
OUT="fixtures/validation/mv-32-two-senders-$STAMP"
mkdir -p "$OUT"

echo "=== building (release) ==="
cargo build --release -p lunalux-pattern -p lunalux-multiview
PATTERN="target/release/lunalux-pattern"
WALL="target/release/lunalux-multiview"
IFACE_ARGS=""
[ -n "$IFACE" ] && IFACE_ARGS="--iface $IFACE"

PIDS=""
cleanup() {
    for pid in $PIDS; do kill "$pid" 2>/dev/null || true; done
    for pid in $PIDS; do wait "$pid" 2>/dev/null || true; done
}
trap cleanup EXIT

wait_for() {
    waited=0
    while [ ! -s "$1" ]; do
        waited=$((waited + 1))
        [ "$waited" -lt 200 ] || { echo "mv32: no $1 after 20 s; see $OUT" >&2; exit 1; }
        sleep 0.1
    done
}

echo "=== the source: $PATTERN_ARGS ==="
# shellcheck disable=SC2086  # deliberately word-split
"$PATTERN" $PATTERN_ARGS --rate 60 --dest 127.0.0.1:20420 --no-nmos \
    --sdp-out "$OUT/source.sdp" --duration $((SECONDS_TO_RUN + 15)) $IFACE_ARGS \
    >"$OUT/pattern.log" 2>&1 &
PIDS="$PIDS $!"
wait_for "$OUT/source.sdp"

echo "=== wall 1: the source, sent on twice — uncompressed and PyroWave at $BPP bpp ==="
# shellcheck disable=SC2086
"$WALL" --sdp "$OUT/source.sdp" --headless --no-nmos --labels off \
    --codec-dir "$CODEC_DIR" --duration $((SECONDS_TO_RUN + 10)) \
    --resend --codec pyrowave --resend-bpp "$BPP" --resend-dest 127.0.0.1:20430 \
    --resend-size 1920x1080 --resend-labels off --no-resend-nmos --resend-sdp "$OUT/b.sdp" \
    --resend20 --resend20-dest 127.0.0.1:20440 --resend20-size 1920x1080 \
    --resend20-labels off --no-resend20-nmos --resend20-sdp "$OUT/a.sdp" \
    $IFACE_ARGS >"$OUT/wall1.log" 2>&1 &
PIDS="$PIDS $!"
wait_for "$OUT/a.sdp"
wait_for "$OUT/b.sdp"

echo "=== wall 2: one difference tile, A − B, for $SECONDS_TO_RUN s ==="
# shellcheck disable=SC2086
"$WALL" --layout difference --tile "diff/a=$OUT/a.sdp" --tile "diff/b=$OUT/b.sdp" \
    --codec-dir "$CODEC_DIR" --no-nmos --duration "$SECONDS_TO_RUN" \
    --snapshot "$OUT/wall2.png" --snapshot-after $((SECONDS_TO_RUN - 5)) \
    $IFACE_ARGS >"$OUT/wall2.log" 2>&1 || echo "mv32: wall 2 exited with an error; see $OUT/wall2.log" >&2

cleanup
trap - EXIT

echo
echo "=== what the difference tile said ==="
grep "difference tile" "$OUT/wall2.log" | sed 's/^lunalux-view: /  /' || echo "  (nothing; see $OUT/wall2.log)"
echo "=== evidence: $OUT ==="
