#!/bin/sh
# The engine's codec acceptance: the compressed path, end to end, through
# a named codec plugin.
#
#   scripts/codec-acceptance.sh [--codec-dir DIR] [--codec ID]
#                               [--max-worst-error N]
#
#   scripts/codec-acceptance.sh                              # the null codec
#   scripts/codec-acceptance.sh --codec pyrowave \
#       --codec-dir /tmp/codecs                              # a real plugin
#
# **This script builds nothing of the plugin's.** A codec directory is
# something a host finds at runtime, and a plugin that had to be built by
# the engine's own scripts would not be a plugin — that is ADR 0015's whole
# point. `lunalux-codec-pyrowave`'s `scripts/acceptance.sh` builds its
# dylib, stages it in a temp directory and calls this script with
# `--codec-dir` pointing there.
#
# What it drives: a real `CodedSender` and `CodedReceiver` over a loopback
# socket, with a deterministic wire-native 4:2:2 10-bit pattern in and
# decoded frames out, through the named plugin loaded by the real
# `CodecRegistry`. What it prints: C-01's panel — bits and packets per
# frame, encode and decode milliseconds mean and worst — plus the worst
# component error and PSNR in the 4:2:2 domain.
#
# With no `--codec-dir` it runs the null codec, so this path is exercised
# by the ordinary gate rather than only when someone points it at a plugin.
#
# Well inside the project's 45 s run cap: the run is a couple of seconds of
# loopback traffic, and the compile is whatever cargo has already done.
set -eu

cd "$(dirname "$0")/.."

CODEC_DIR=""
CODEC=""
MAX_WORST_ERROR=""

usage() {
    sed -n '2,30p' "$0" | sed 's/^# \{0,1\}//'
    exit "${1:-0}"
}

while [ $# -gt 0 ]; do
    case "$1" in
        --codec-dir)
            [ $# -ge 2 ] || { echo "codec-acceptance: --codec-dir needs a directory" >&2; exit 2; }
            CODEC_DIR="$2"; shift 2 ;;
        --codec)
            [ $# -ge 2 ] || { echo "codec-acceptance: --codec needs a codec id" >&2; exit 2; }
            CODEC="$2"; shift 2 ;;
        --max-worst-error)
            [ $# -ge 2 ] || { echo "codec-acceptance: --max-worst-error needs a number" >&2; exit 2; }
            MAX_WORST_ERROR="$2"; shift 2 ;;
        -h|--help) usage 0 ;;
        *) echo "codec-acceptance: unknown argument $1" >&2; usage 2 ;;
    esac
done

if [ -n "$CODEC_DIR" ]; then
    [ -d "$CODEC_DIR" ] || {
        echo "codec-acceptance: no such codec directory: $CODEC_DIR" >&2
        exit 1
    }
    # Absolute, because the test process does not share this script's cwd.
    CODEC_DIR="$(cd "$CODEC_DIR" && pwd)"
    export LUNALUX_CODEC_DIR="$CODEC_DIR"
    echo "codec directory: $CODEC_DIR"
    ls -1 "$CODEC_DIR" | sed 's/^/  /'
else
    echo "codec directory: none given — running the in-repo null codec"
fi

[ -n "$CODEC" ] && export LUNALUX_CODEC="$CODEC"
[ -n "$MAX_WORST_ERROR" ] && export LUNALUX_CODEC_MAX_WORST_ERROR="$MAX_WORST_ERROR"

# Both tools read the settings file unless told otherwise, and a developer
# whose own config names an interface would be measuring something CI could
# never reproduce. A path that is deliberately absent means "built-in
# defaults and nothing else" — `lunalux-config` never creates a file.
export LUNALUX_CONFIG=/tmp/lunalux-tests-deliberately-absent-settings.toml

echo
echo "=== the compressed path, through ${CODEC:-the null codec} ==="

# `--release`, because the panel is the point and a debug panel is not
# comparable to anything. C-01's numbers are release-build numbers, and the
# gap is not a detail: the ruling-8 unpack pass measures **0.95 ms** at 720p
# in release and **86 ms** in debug, a ~90x difference on a per-sample loop
# whose bounds checks dominate when they are not elided. Reporting the debug
# figure beside C-01's would not be a slower number, it would be a
# meaningless one.
#
# The correctness assertions hold either way; it is only the timings that
# need this. The gate still runs the same test in debug, where it proves the
# path works and says nothing about speed.
#
# `--test-threads 1` because the run binds a loopback port and paces to a
# media clock: a second test sharing the machine would be measuring
# contention. `--nocapture` because the panel is the point.
cargo test --release -p lunalux-stream --test codec_acceptance -- \
    --nocapture --test-threads 1

echo
echo "=================================================================="
echo "engine codec acceptance: PASS (${CODEC:-null})"
echo "=================================================================="
