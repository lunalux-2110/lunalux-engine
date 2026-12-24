#!/bin/bash
# LX-11: the wall re-sends on Linux — measured.
#
# Run on the Linux machine itself (a terminal on the Linux box, or over ssh):
#
#   bash scripts/lx11-linux-resend.sh                        # 2x2, PyroWave + raw at 1080p60, 45 s
#   bash scripts/lx11-linux-resend.sh --resend-size 3840x2160 --no-raw   # the 4K PyroWave wall
#   bash scripts/lx11-linux-resend.sh --tile4-sdp FILE       # tile 4 from a stream already running
#   bash scripts/lx11-linux-resend.sh --tile-sdps DIR        # tiles 1-3 from tile1-3.sdp in DIR, not NMOS
#   bash scripts/lx11-linux-resend.sh --pattern-rows         # this box also sends two 1080p60 patterns
#   bash scripts/lx11-linux-resend.sh --fps 30               # both outputs at 30 fps (MV-22)
#   bash scripts/lx11-linux-resend.sh --rate half            # the wall at half rate (MV-20), outputs on auto
#   bash scripts/lx11-linux-resend.sh --resend-large-packets # the PyroWave output in large packets (TR-10)
#   bash scripts/lx11-linux-resend.sh --analyze DIR          # the numbers again, from a run's folder
#
# The wall is four 1080p60 tiles: converter A's SDI 1-3 (read off its NMOS
# node, so whatever is on those inputs today) and one colour-bars pattern
# this script starts on this machine and stops after — or, with
# --tile4-sdp, a stream that is already running (a Bench pattern row), so
# the run adds no sender of its own to the link. The wall opens on
# this machine's desktop, is not advertised on NMOS, and re-sends:
#
#   PyroWave  239.20.11.1:20000   (--resend-size, default 1920x1080)
#   raw -20   239.20.11.2:20002   (1920x1080; --no-raw leaves it off)
#
# What a run prints, from the wall's own closing lines and its run log:
# compose (render thread and GPU), encode, the raw wall's GPU pack and its
# one copy, and late packets on each output — plus the GPU's utilisation
# once a second — and, since LX-13, where the tiles' packets die, layer by
# layer: the NIC (`ethtool -S`), the kernel (`/proc/net/snmp`, softnet, CPU
# time per core), each socket's drop counter (`/proc/net/udp`, sampled once
# a second) and the session (scripts/lx13-layers.py). Everything lands in one folder under
# ~/lunalux/scratch/lx11/ (LX-08's layout), so a session on another machine
# can be handed the folder.
#
# Watching it with your own eyes is a separate step, and the one the
# acceptance turns on: patch the raw wall into a converter's SDI output
# and the PyroWave wall into a Mac's Viewer from Settings (Connections),
# while a run with a longer --duration is up.
set -u

DURATION=45
RESEND_SIZE=1920x1080
RAW=yes
IFACE=ens6
BIN="$HOME/.local/bin"
CODEC_DIR="$HOME/.local/share/lunalux/codecs"
CONVERTER=""   # --converter ADDR, else LUNALUX_CONVERTER_A, else scripts/fleet.env
ANALYZE=""
TILE4=""
TILE_SDPS=""
PATTERN_ROWS=""
FPS=""
RATE=""
LARGE=""
while [ $# -gt 0 ]; do
    case "$1" in
        --duration) DURATION="$2"; shift 2 ;;
        --resend-size) RESEND_SIZE="$2"; shift 2 ;;
        --no-raw) RAW=""; shift ;;
        --iface) IFACE="$2"; shift 2 ;;
        --bin) BIN="$2"; shift 2 ;;
        --codec-dir) CODEC_DIR="$2"; shift 2 ;;
        --converter) CONVERTER="$2"; shift 2 ;;
        --analyze) ANALYZE="$2"; shift 2 ;;
        --tile4-sdp) TILE4="$2"; shift 2 ;;
        --tile-sdps) TILE_SDPS="$2"; shift 2 ;;
        --pattern-rows) PATTERN_ROWS=yes; shift ;;
        --fps) FPS="$2"; shift 2 ;;
        --rate) RATE="$2"; shift 2 ;;
        --resend-large-packets) LARGE=yes; shift ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done
if [ -z "$CONVERTER" ]; then
    # This runs on the Linux box, which may have no fleet.env: --converter
    # or the environment is enough.
    [ -n "${LUNALUX_CONVERTER_A:-}" ] || source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib-fleet.sh" || exit 1
    CONVERTER=$LUNALUX_CONVERTER_A
fi

analyze() {
    local out="$1"
    echo
    echo "== the wall's closing lines"
    grep -E "re-send —|GPU ms/frame" "$out/wall.txt" | sed 's/^/  /'
    echo
    echo "== GPU budget, mean of the run log's one-second windows (ms a frame)"
    python3 - "$out/wall.jsonl" <<'EOF'
import json, sys
keys = {}
for line in open(sys.argv[1]):
    try:
        event = json.loads(line)
    except ValueError:
        continue
    if event.get("event") != "gpu_budget":
        continue
    for key, value in event.items():
        if key.endswith("_ms") and isinstance(value, (int, float)):
            keys.setdefault(key, []).append(value)
if not keys:
    print("  (no gpu_budget events — no TIMESTAMP_QUERY on this device?)")
for key, values in keys.items():
    print(f"  {key:16} {sum(values) / len(values):7.3f} mean  {max(values):7.3f} worst  over {len(values)} s")
EOF
    echo
    echo "== GPU utilisation (nvidia-smi, once a second)"
    # `+ 0` makes each sample a number: a field changed by gsub is a string,
    # and "7" > "45" as strings (MV-25).
    awk -F, 'NR > 0 { v = $2 + 0; s += v; n++; if (v > m) m = v }
             END { if (n) printf "  %.0f %% mean, %d %% worst over %d samples\n", s / n, m, n }' \
        "$out/gpu.csv"
    if [ -e "$out/layers/before-ethtool.txt" ]; then
        echo
        python3 "$(dirname "$0")/lx13-layers.py" "$out"
    fi
}

# One snapshot of every layer's counters, for lx13-layers.py to subtract.
snapshot() {
    local dir="$1/layers" tag="$2"
    mkdir -p "$dir"
    ethtool -S "$IFACE" > "$dir/$tag-ethtool.txt" 2>&1
    cat /proc/net/snmp > "$dir/$tag-snmp.txt"
    cat /proc/net/softnet_stat > "$dir/$tag-softnet.txt"
    cat /proc/stat > "$dir/$tag-stat.txt"
    cat /proc/softirqs > "$dir/$tag-softirqs.txt"
    cat /proc/interrupts > "$dir/$tag-interrupts.txt"
    {
        ethtool -g "$IFACE"; ethtool -c "$IFACE"; ethtool -n "$IFACE" rx-flow-hash udp4
        sysctl net.core.rmem_max net.core.rmem_default net.core.netdev_max_backlog \
            net.core.netdev_budget net.core.netdev_budget_usecs net.core.busy_read net.core.busy_poll
    } > "$dir/$tag-settings.txt" 2>&1
}

if [ -n "$ANALYZE" ]; then
    analyze "$ANALYZE"
    exit 0
fi

[ -x "$BIN/lunalux-multiview" ] ||
    { echo "no $BIN/lunalux-multiview (--bin DIR names another build)" >&2; exit 1; }
# The pattern is only a source: a branch's build directory may not have
# one, and the installed one does the same job.
PATTERN_BIN="$BIN/lunalux-pattern"
[ -x "$PATTERN_BIN" ] || PATTERN_BIN="$HOME/.local/bin/lunalux-pattern"
[ -x "$PATTERN_BIN" ] || { echo "no lunalux-pattern in $BIN or ~/.local/bin" >&2; exit 1; }
[ -e "$CODEC_DIR/lunalux-codec-pyrowave.so" ] ||
    { echo "no PyroWave plugin in $CODEC_DIR" >&2; exit 1; }

# The desktop session's display, for a run started over ssh.
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
export WAYLAND_DISPLAY="${WAYLAND_DISPLAY:-wayland-0}"

# LX-13: a measurement holds the machine's gate lock, so another session's
# gate on this box waits for it instead of loading every core under it
# (scripts/lib-gate-lock.sh). A gate already running is waited for, loudly.
# shellcheck source=lib-gate-lock.sh
source "$(dirname "$0")/lib-gate-lock.sh"
gate_lock_acquire
echo "lx11-linux-resend.sh (a wall measurement) since $(date +%T)" > "$GATE_LOCK_INFO" 2>/dev/null

STAMP="$(date +%Y%m%d-%H%M%S)"
OUT="$HOME/lunalux/scratch/lx11/$STAMP"
mkdir -p "$OUT"
echo "==> $OUT"

if [ -n "$TILE_SDPS" ]; then
    echo "==> tiles 1-3: $TILE_SDPS/tile1-3.sdp"
    for n in 1 2 3; do
        cp "$TILE_SDPS/tile$n.sdp" "$OUT/tile$n.sdp" || exit 1
        echo "    tile$n: $(grep -m1 '^c=' "$OUT/tile$n.sdp")"
    done
else
echo "==> tiles 1-3: converter $CONVERTER's SDI 1-3, read off its NMOS node"
python3 - "$CONVERTER" "$OUT" <<'EOF' || exit 1
import json, sys, urllib.request
host, out = sys.argv[1], sys.argv[2]
senders = json.load(urllib.request.urlopen(f"http://{host}:8090/x-nmos/node/v1.3/senders/", timeout=3))
found = {}
for sender in senders:
    try:
        sdp = urllib.request.urlopen(sender["manifest_href"], timeout=3).read().decode()
    except Exception:
        continue
    if "m=video" in sdp and " raw/" in sdp:
        found[sender["label"]] = sdp
for n in (1, 2, 3):
    sdp = found.get(f"SDI {n}")
    if sdp is None:
        sys.exit(f"converter {host} has no raw video sender for SDI {n}")
    open(f"{out}/tile{n}.sdp", "w").write(sdp)
    group = [line for line in sdp.splitlines() if line.startswith("c=")]
    print(f"    tile{n}: SDI {n} {group[0] if group else ''}")
EOF
fi

PATTERN=""
if [ -n "$TILE4" ]; then
    echo "==> tile 4: $TILE4"
    cp "$TILE4" "$OUT/tile4.sdp" || exit 1
else
    echo "==> tile 4: a 1080p60 pattern from this machine"
    "$PATTERN_BIN" bars --level 100 --ptp --ptp-wait 2 --no-nmos --size 1920x1080 \
        --rate 60 --dest 239.21.11.4:5004 --sdp-out "$OUT/tile4.sdp" --iface "$IFACE" \
        --name "$(hostname) · LX-11 pattern" > "$OUT/pattern.txt" 2>&1 &
    PATTERN=$!
    trap 'kill $PATTERN 2>/dev/null' EXIT
    for _ in $(seq 1 50); do [ -s "$OUT/tile4.sdp" ] && break; sleep 0.2; done
    [ -s "$OUT/tile4.sdp" ] || { echo "the pattern wrote no SDP:"; cat "$OUT/pattern.txt"; exit 1; }
fi

# The box's own sending, as when its two Bench pattern rows are on: two
# more 1080p60 patterns out of the same NIC, to groups nothing here joins.
ROWS=()
if [ -n "$PATTERN_ROWS" ]; then
    echo "==> this box also sends two 1080p60 patterns (239.21.13.1-2)"
    for n in 1 2; do
        "$PATTERN_BIN" bars --level 100 --ptp --ptp-wait 2 --no-nmos --size 1920x1080 \
            --rate 60 --dest "239.21.13.$n:5004" --iface "$IFACE" \
            --name "$(hostname) · LX-13 row $n" > "$OUT/row$n.txt" 2>&1 &
        ROWS+=($!)
    done
    trap 'kill $PATTERN ${ROWS[*]} 2>/dev/null' EXIT
    sleep 3
fi

ARGS=(--layout 2x2 --no-nmos --iface "$IFACE" --duration "$DURATION" --log "$OUT/wall.jsonl"
      --codec-dir "$CODEC_DIR"
      --sdp "$OUT/tile1.sdp" --sdp "$OUT/tile2.sdp" --sdp "$OUT/tile3.sdp" --sdp "$OUT/tile4.sdp"
      --resend --no-resend-nmos --resend-dest 239.20.11.1:20000 --resend-size "$RESEND_SIZE"
      --resend-iface "$IFACE" --resend-sdp "$OUT/resend.sdp")
if [ -n "$RAW" ]; then
    ARGS+=(--resend20 --no-resend20-nmos --resend20-dest 239.20.11.2:20002
           --resend20-size 1920x1080 --resend20-iface "$IFACE" --resend20-sdp "$OUT/resend20.sdp")
    [ -n "$FPS" ] && ARGS+=(--resend20-fps "$FPS")
fi
[ -n "$FPS" ] && ARGS+=(--resend-fps "$FPS")
[ -n "$RATE" ] && ARGS+=(--rate "$RATE")
[ -n "$LARGE" ] && ARGS+=(--resend-large-packets on)

{
    echo "machine: $(hostname), $(uname -r)"
    echo "gpu: $(nvidia-smi --query-gpu=name,driver_version --format=csv,noheader 2>/dev/null)"
    echo "outputs' rate: ${FPS:-the default}; the wall's rate: ${RATE:-full}"
    echo "PyroWave packets: $([ -n "$LARGE" ] && echo "large (8000-byte budget)" || echo standard)"
    echo "wall: 2x2 1080p60 tiles; PyroWave $RESEND_SIZE; raw $([ -n "$RAW" ] && echo 1920x1080 || echo off); $DURATION s"
    echo "this box's own pattern rows: $([ -n "$PATTERN_ROWS" ] && echo "two, 1080p60" || echo off)"
    echo "command: $BIN/lunalux-multiview ${ARGS[*]}"
} > "$OUT/run.txt"
cat "$OUT/run.txt" | sed 's/^/    /'

echo "==> the wall, $DURATION s"
nvidia-smi --query-gpu=timestamp,utilization.gpu --format=csv,noheader -l 1 \
    > "$OUT/gpu.csv" 2>/dev/null &
SMI=$!
snapshot "$OUT" before
# Each socket's drop counter (the last column of /proc/net/udp), once a
# second: the wall's own "drops" are its thread's, never the kernel's.
( while :; do echo "t $(date +%s.%N)"; awk 'NR > 1 && $13 > 0' /proc/net/udp; sleep 1; done ) \
    > "$OUT/layers/udp.txt" 2>&1 &
UDP=$!
# Any build on this machine during the run, once a second: a gate that
# does not take the lock (an old script, a plain cargo) still shows here.
( while :; do echo "$(date +%T) $(pgrep -xc 'cargo|rustc|clippy-driver|cargo-nextest')"; sleep 1; done ) \
    > "$OUT/layers/foreign.txt" 2>&1 &
FOREIGN=$!
trap 'kill $PATTERN ${ROWS[*]} $SMI $UDP $FOREIGN 2>/dev/null; gate_lock_release' EXIT
echo "    started $(date +%T)"
"$BIN/lunalux-multiview" "${ARGS[@]}" > "$OUT/wall.txt" 2>&1
echo "    exit $?, ended $(date +%T)"
kill $SMI $UDP $FOREIGN 2>/dev/null
snapshot "$OUT" after

analyze "$OUT"
echo
echo "==> folder: $OUT"
