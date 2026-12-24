#!/bin/bash
# R-47: R-44's wall measurement with another Mac as the wall — is the
# ceiling R-44 found (a fanless Air throttling under 4 tiles + a 4K
# PyroWave output) the Air's, or the software's?
#
#   bash scripts/r47-wall-envelope.sh --wall r44                 # 45 s
#   bash scripts/r47-wall-envelope.sh --wall r44 --duration 300
#   bash scripts/r47-wall-envelope.sh --wall heavy --no-resend
#   bash scripts/r47-wall-envelope.sh --wall r44 --bin target/release   # a branch's wall
#   bash scripts/r47-wall-envelope.sh --wall r44 --rate half            # MV-20
#   bash scripts/r47-wall-envelope.sh --wall r44 --remote-env LUNALUX_CODEC_TIMING=1   # C-13
#
# Run from the dev Mac. The wall runs on --host (Mac B) inside this
# ssh session: Mac B's Local Network privacy denies multicast to a
# process whose ssh session has gone (see the Mac B notes), so the
# session is held for the whole run. The patterns are sent from this Mac,
# since the Mac that used to send them is now the wall.
#
# The walls (four tiles, raw 4:2:2 10-bit):
#   r44    the bench-day wall R-44 measured: 2×720p60 patterns + SDI 1
#          (1080p60) + Unit B .01 (1080p59.94). ~7.6 Gb/s in.
#   heavy  the heaviest four raw tiles a 10 GbE link carries: SDI 1-3
#          (1080p60) + one 720p60 pattern. ~9.0 Gb/s in. Four 1080p60
#          (~10.5 Gb/s) do not fit the link on any machine.
#
# The converter SDPs come from this Mac's saved wall 1 (SDI 1, Unit B .01);
# SDI 2 and 3 are SDI 1's with their own group and port (the converter
# advertises 239.10.10.2:5005 and 239.10.10.3:5006). Evidence lands in
# fixtures/validation/r47-<stamp>-<wall>-4k<on|off>/, the wall's
# own folder under <host>/, and the table in analysis.txt.
#
# `--bin DIR` (MV-19) runs DIR's lunalux-multiview as the wall instead of
# the one installed on --host: it is copied into the run's folder there
# and removed with it. `--codec FILE` does the same for the PyroWave
# plugin; `--resend-size` / `--resend-fps` change the output's shape.
#
# `--remote-env NAME=VALUE` (C-13, repeatable) sets a variable in the wall's
# environment on --host, e.g. `LUNALUX_CODEC_TIMING=1` for the codec's
# per-stage encode times in the wall's own stderr (its wall.txt). Before
# this, in-wall codec timing needed a copy of the script. The value is
# limited to letters, digits and `_ . / : , = + -`, because it is spliced
# into the remote shell's command line; anything else is refused by name.
# The variables a run used are written to remote-env.txt in its folder.
set -u
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib-fleet.sh" || exit 1

WALL=r44
DURATION=45
RESEND=yes
HOST=${LUNALUX_MAC_B}
HOST_IFACE=en0
IFACE=en5
WALL_BIN=""
CODEC=""
EXTRA=""
RATE=full
REMOTE_VARS=()
while [ $# -gt 0 ]; do
    case "$1" in
        --wall) WALL="$2"; shift 2 ;;
        --duration) DURATION="$2"; shift 2 ;;
        --no-resend) RESEND=""; shift ;;
        --host) HOST="$2"; shift 2 ;;
        --host-iface) HOST_IFACE="$2"; shift 2 ;;
        --iface) IFACE="$2"; shift 2 ;;
        --bin) WALL_BIN="$2"; shift 2 ;;
        --codec) CODEC="$2"; shift 2 ;;
        --resend-size|--resend-fps) EXTRA="$EXTRA $1 $2"; shift 2 ;;
        --rate) RATE="$2"; EXTRA="$EXTRA --rate $2"; shift 2 ;;
        --remote-env)
            [[ "$2" =~ ^[A-Za-z_][A-Za-z0-9_]*=[A-Za-z0-9_./:,=+-]*$ ]] ||
                { echo "--remote-env wants NAME=VALUE, the value only [A-Za-z0-9_./:,=+-]: $2" >&2; exit 2; }
            REMOTE_VARS+=("$2"); shift 2 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${LUNALUX_BIN:-$HOME/Applications/LunaLux/bin}"
SUPPORT="$HOME/Library/Application Support/LunaLux"
STAMP="$(date +%Y%m%d-%H%M%S)"
OUT="$ROOT/fixtures/validation/r47-$STAMP-$WALL-4k$([ -n "$RESEND" ] && echo on || echo off)$([ "$RATE" = full ] || echo "-$RATE")"
REMOTE="r47/$STAMP"
SSH=(ssh -o BatchMode=yes -o ConnectTimeout=5 -o ServerAliveInterval=15 "$HOST")
OUTPUT=$([ -n "$RESEND" ] && echo on || echo off)
mkdir -p "$OUT/sdp"
echo "r47: $WALL wall on $HOST for ${DURATION}s, 4K PyroWave output $OUTPUT, $RATE rate"
echo "r47: results in $OUT"

# Converter SDPs from the saved wall; tile 3 is SDI 1, tile 4 Unit B .01.
python3 - "$SUPPORT/nmos-node-state.active.json" "$OUT/sdp" <<'EOF' || exit 1
import json, sys
state, out = sys.argv[1], sys.argv[2]
rx = json.load(open(state))["receivers"]
def sdp(tile):
    return rx[f"lunalux-multiview:{tile}"]["activation"]["transport_file"]["data"]
sdi1, unitb = sdp(3), sdp(4)
assert "239.10.10.1" in sdi1 and "UnitB" in unitb, "wall 1's tiles 3/4 have moved"
open(f"{out}/sdi1.sdp", "w").write(sdi1)
open(f"{out}/unitb.sdp", "w").write(unitb)
for n, port in ((2, 5005), (3, 5006)):
    s = sdi1.replace("239.10.10.1", f"239.10.10.{n}").replace("m=video 5004", f"m=video {port}") \
            .replace("s=SDI 1", f"s=SDI {n}")
    s = "".join(l for l in s.splitlines(True) if not l.startswith("a=ssrc:"))
    open(f"{out}/sdi{n}.sdp", "w").write(s)
EOF

# Patterns from this Mac: their SDPs first (exactly what they will send).
pattern_sdp() {  # n size
    "$BIN/lunalux-pattern" bars --size "$2" --rate 60 --dest "239.21.30.$1:5031" \
        --iface "$IFACE" --no-nmos --sdp-only --sdp-out "$OUT/sdp/pattern$1.sdp" >/dev/null
}
case "$WALL" in
    r44)
        PATTERNS=(1 2)
        pattern_sdp 1 1280x720 && pattern_sdp 2 1280x720 || exit 1
        TILES=(pattern1 pattern2 sdi1 unitb) ;;
    heavy)
        PATTERNS=(1)
        pattern_sdp 1 1280x720 || exit 1
        TILES=(pattern1 sdi1 sdi2 sdi3) ;;
    *) echo "unknown wall: $WALL (r44|heavy)" >&2; exit 2 ;;
esac
for i in 0 1 2 3; do cp "$OUT/sdp/${TILES[$i]}.sdp" "$OUT/sdp/tile$((i + 1)).sdp"; done

"${SSH[@]}" "mkdir -p ~/$REMOTE/scripts" || exit 1
scp -q "$ROOT/scripts/r44-wall-loss.sh" "$HOST:$REMOTE/scripts/" || exit 1
scp -q "$OUT"/sdp/tile?.sdp "$HOST:$REMOTE/" || exit 1
REMOTE_ENV=""
if [ -n "$WALL_BIN" ]; then
    "${SSH[@]}" "mkdir -p ~/$REMOTE/bin" || exit 1
    scp -q "$WALL_BIN/lunalux-multiview" "$HOST:$REMOTE/bin/" || exit 1
    git -C "$ROOT" describe --tags --always --dirty >"$OUT/wall-build.txt" 2>/dev/null
    "${SSH[@]}" "cat > ~/$REMOTE/VERSION" <"$OUT/wall-build.txt"
    REMOTE_ENV="LUNALUX_BIN=~/$REMOTE/bin"
fi
if [ ${#REMOTE_VARS[@]} -gt 0 ]; then
    REMOTE_ENV="$REMOTE_ENV ${REMOTE_VARS[*]}"
    printf '%s\n' "${REMOTE_VARS[@]}" >"$OUT/remote-env.txt"
fi
if [ -n "$CODEC" ]; then
    "${SSH[@]}" "mkdir -p ~/$REMOTE/codecs" || exit 1
    scp -q "$CODEC" "$HOST:$REMOTE/codecs/lunalux-codec-pyrowave.dylib" || exit 1
    EXTRA="$EXTRA --codec-dir ~/$REMOTE/codecs"
fi

# The patterns outlast the wall on both ends, so it never sees them start
# or stop; this Mac's own send count brackets the run.
netstat -I "$IFACE" -b >"$OUT/sender-netstat-before.txt"
for n in "${PATTERNS[@]}"; do
    "$BIN/lunalux-pattern" bars --size 1280x720 --rate 60 --dest "239.21.30.$n:5031" \
        --iface "$IFACE" --name "${LUNALUX_MAC_A} · Pattern $n" --no-nmos \
        --duration $((DURATION + 30)) --interval 10 >"$OUT/pattern$n.txt" 2>&1 &
done
sleep 5

ARGS="--no-patterns --sdp-dir ~/$REMOTE --iface $HOST_IFACE --duration $DURATION --out ~/$REMOTE/run"
[ -n "$RESEND" ] || ARGS="$ARGS --no-resend"
ARGS="$ARGS$EXTRA"
"${SSH[@]}" "$REMOTE_ENV bash ~/$REMOTE/scripts/r44-wall-loss.sh $ARGS" 2>&1 | tee "$OUT/remote.txt"

wait
netstat -I "$IFACE" -b >"$OUT/sender-netstat-after.txt"
scp -q -r "$HOST:$REMOTE/run" "$OUT/$HOST" || exit 1
"${SSH[@]}" "rm -rf ~/$REMOTE"
bash "$ROOT/scripts/r44-wall-loss.sh" --analyze "$OUT/$HOST" 2>&1 | tee "$OUT/analysis.txt"
echo "r47: patterns sent from this Mac:"
for n in "${PATTERNS[@]}"; do tail -n 2 "$OUT/pattern$n.txt" | sed "s/^/  $n: /"; done
