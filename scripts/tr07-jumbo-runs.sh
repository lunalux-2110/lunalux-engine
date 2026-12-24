#!/bin/bash
# TR-07: the jumbo runs, lights out. Does sending fewer, larger packets
# (8000-byte payloads) let LunaLux machines do more before they run out of
# CPU or heat?
#
#   bash scripts/tr07-jumbo-runs.sh                 # every phase, full length
#   bash scripts/tr07-jumbo-runs.sh --smoke         # every phase at 10 s
#   bash scripts/tr07-jumbo-runs.sh --phase 2       # one phase (1, 1b, 2, 3, 4 or 5)
#   bash scripts/tr07-jumbo-runs.sh --phase "4 5"   # TR-09's runs (folder tr09-<stamp>)
#   bash scripts/tr07-jumbo-runs.sh --analyze DIR   # every table, from a folder
#
# Run on Mac A (the M2 Air). It drives Mac B (M1 Mini) and the Linux box
# (Ubuntu) over ssh. Nothing waits on a person.
#
#   Phase 1  what a sender saves: 1208 vs 8000 bytes of payload, the same
#            picture, a LunaLux receiver (lunalux-probe live) at the far
#            end. 45 s each.
#   Phase 2  R-44's wall on Mac A with its 4K PyroWave output, its four
#            tiles sent as patterns by the Linux box (2x1080p60) and Mac B
#            (2x720p60): A 1208 full rate, B 8000 full, C 8000 half.
#            5 minutes each, through scripts/r44-wall-loss.sh.
#   Phase 3  Mac A sends one 1080p60 moving pattern to Mac B, as the
#            P-06 soak's sender did: D 1208, E 8000. 30 minutes each.
#
# TR-09 adds two phases, 30 minutes a run, each after 15 minutes idle
# (cooled by time: TR-07 found the probe reads the clock, which recovers in
# seconds, not the chassis):
#   Phase 4  phase 2's wall at 8000 for 30 minutes: F full rate, G half.
#            A LunaLux receiver on the Linux box takes the wall's 4K output, to
#            see what reaches a far end (MV-22 fixed its truncation).
#   Phase 5  P-06's soak geometry: Mac A sends one moving 1080p60 to
#            Mac B AND receives and shows two 1080p60 from Mac B in a
#            viewer window. H at 1208, then I at 8000 (any bias is then
#            against jumbo).
# TR-09's groups are 239.20.29.17-32. Its runs also need Mac B and
# the Linux box free of builds, and hold the Linux box's gate lock while it sends.
#
# The rules it keeps (the brief's):
# - Own groups only, 239.20.29.1-16, never advertised (--no-nmos). Nothing
#   is addressed to a converter and no route is touched.
# - Every sender and receiver has a --duration, so it ends by itself even
#   if this script dies. After every run each machine is checked for a
#   leftover of ours, which is killed and written down.
# - No system setting is changed on any machine.
# - Mac B: senders and receivers run inside a held ssh session (Local
#   Network privacy), and no python3 there (Apple's stub opens a dialog).
# - Phases 2 and 3 wait for Mac A to be quiet (no cargo, rustc or
#   nextest for 10 minutes, 1-minute load under 3; up to 3 hours, then run
#   anyway and say so), cool it (the fixed-work probe back within 15 % of
#   its first idle reading, up to 30 minutes), hold the machine's gate
#   lock for the run, and watch for foreign builds during it. A disturbed
#   run is repeated once.
#
# Evidence: one folder, fixtures/validation/tr07-<stamp>/ in the main
# checkout (a worktree's untracked files die with it), a sub-folder per
# run, and progress.txt, which gains a line at the start and end of every
# run and every 5 minutes of waiting.
#
# Each run records, on every machine in it (the "node" half of this
# script, which is copied to the others and needs only bash, perl, top
# and the OS's own counters): the sender's closing line and run log, the
# receiver's counters and run log, the interface's own packet counts
# before, after and once a second, top once a second (kernel_task and our
# processes on a Mac; the same plus the CPU line on Linux), the
# fixed-work probe (R-44's, in perl on every machine so one probe is
# compared with itself), the load average and a temperature.
set -u
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib-fleet.sh" || exit 1

SELF="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"

# =====================================================================
# Node mode: runs on any of the three machines. bash + perl + top only.
#   tr07-jumbo-runs.sh --node DIR SECS IFACE CMDFILE
# Starts the samplers, runs every line of CMDFILE at once (each line is
# one bash command; $DIR, $BIN and $IFACE are set), waits for all of
# them, takes the after-counters and stops the samplers.
# =====================================================================

node_bin() {
    if [ -n "${TR07_BIN:-}" ]; then echo "$TR07_BIN"
    elif [ "$(uname)" = Darwin ]; then echo "$HOME/Applications/LunaLux/bin"
    else echo "$HOME/.local/bin"; fi
}

node_counters() { # DIR TAG IFACE
    local d=$1 tag=$2 ifc=$3
    date +%s >"$d/when-$tag.txt"
    if [ "$(uname)" = Darwin ]; then
        netstat -ibn -I "$ifc" >"$d/ifstat-$tag.txt" 2>&1
        netstat -s -p udp >"$d/udp-$tag.txt" 2>&1
        skywalkctl interface >"$d/skywalk-$tag.txt" 2>/dev/null
    else
        for c in rx_packets rx_bytes tx_packets tx_bytes rx_dropped rx_missed_errors rx_errors; do
            echo "$c $(cat "/sys/class/net/$ifc/statistics/$c" 2>/dev/null)"
        done >"$d/ifstat-$tag.txt"
        ethtool -S "$ifc" >"$d/ethtool-$tag.txt" 2>&1
        cat /proc/net/snmp >"$d/snmp-$tag.txt" 2>&1
        cat /proc/net/softnet_stat >"$d/softnet-$tag.txt" 2>&1
    fi
}

# Once a second: epoch, 1-minute load, the interface's packets and bytes
# in and out; on Linux also the aggregate CPU jiffies (user nice system
# idle iowait irq softirq); every 5 s a temperature (a Mac's battery,
# which is the Air's only rootless one; Linux's coretemp package).
node_sampler() { # DIR SECS IFACE
    local d=$1 secs=$2 ifc=$3 end i=0 temp=""
    end=$(($(date +%s) + secs))
    if [ "$(uname)" = Darwin ]; then
        echo "# epoch load1 ipkts ibytes opkts obytes temp_c" >"$d/samples.txt"
        while [ "$(date +%s)" -lt "$end" ]; do
            if [ $((i % 5)) -eq 0 ]; then
                temp=$(ioreg -rc AppleSmartBattery -d1 2>/dev/null |
                    awk '/^ *"Temperature" =/ {printf "%.2f", $3 / 100}')
            fi
            echo "$(date +%s) $(sysctl -n vm.loadavg | awk '{print $2}') $(netstat -ibn -I "$ifc" |
                awk 'NR == 2 { if ($4 ~ /:/) print $5, $7, $8, $10; else print $4, $6, $7, $9 }') ${temp:--}" \
                >>"$d/samples.txt"
            i=$((i + 1))
            sleep 1
        done
    else
        local hw
        for hw in /sys/class/hwmon/hwmon*; do
            [ "$(cat "$hw/name" 2>/dev/null)" = coretemp ] && break
        done
        echo "# epoch load1 ipkts ibytes opkts obytes temp_c cpu_user nice system idle iowait irq softirq" >"$d/samples.txt"
        local s=/sys/class/net/$ifc/statistics
        while [ "$(date +%s)" -lt "$end" ]; do
            if [ $((i % 5)) -eq 0 ]; then
                temp=$(awk '{printf "%.1f", $1 / 1000}' "$hw/temp1_input" 2>/dev/null)
            fi
            echo "$(date +%s) $(cut -d' ' -f1 /proc/loadavg) $(cat $s/rx_packets $s/rx_bytes $s/tx_packets $s/tx_bytes | tr '\n' ' ')${temp:--} $(awk '/^cpu / {print $2, $3, $4, $5, $6, $7, $8}' /proc/stat)" \
                >>"$d/samples.txt"
            i=$((i + 1))
            sleep 1
        done
    fi
}

# R-44's fixed-work probe, in perl everywhere: the same piece of work every
# 2 s, timed. Only a step within one machine's run means anything.
node_probe() { # SECS
    perl -MTime::HiRes=time,sleep -e '
        $| = 1; my $start = time; my $end = $start + $ARGV[0];
        while (time < $end) {
            my $t = time; my $x = 0;
            $x += $_ * $_ for 1 .. 2_000_000;
            printf "%d %7.1f %8.1f\n", time, time - $start, 1000 * (time - $t);
            sleep 2;
        }' "$1"
}

# The cooling probe: the fastest of five, each four times R-44's work. On
# an M-series Mac a short timing is bimodal (a performance or an
# efficiency core: ~46 or ~75 ms on the idle Air, and 43-59 ms even as
# the fastest of five), so it cannot support a 15 % test. This one read
# 254-272 ms idle, five times running: the performance core at the clock
# of the moment, which is what heat moves. It is not comparable with the
# in-run probe's numbers, only with itself.
probe_once() {
    perl -MTime::HiRes=time,sleep -e '
        my $min;
        for (1 .. 5) {
            my $t = time; my $x = 0;
            $x += $_ * $_ for 1 .. 8_000_000;
            my $ms = 1000 * (time - $t);
            $min = $ms if !defined $min || $ms < $min;
            sleep 0.3;
        }
        printf "%.1f\n", $min;'
}

node_top() { # DIR SECS
    if [ "$(uname)" = Darwin ]; then
        top -l "$2" -s 1 -n 15 -o cpu -stats pid,command,cpu >"$1/top.txt" 2>&1
    else
        top -b -d 1 -n "$2" -w 200 >"$1/top.txt" 2>&1
    fi
}

node_main() { # DIR SECS IFACE CMDFILE
    DIR=$1
    local secs=$2 cmds=$4 pids="" samplers="" p line
    IFACE=$3
    BIN=$(node_bin)
    export DIR IFACE BIN
    mkdir -p "$DIR" || exit 1
    {
        echo "host $(hostname -s 2>/dev/null || hostname)"
        echo "iface $IFACE"
        echo "bin $BIN"
        echo "build $(cat "$BIN/../VERSION" 2>/dev/null || "$BIN/lunalux-pattern" --version 2>/dev/null)"
        if [ "$(uname)" = Darwin ]; then
            ifconfig "$IFACE" | head -2
            sysctl hw.model debug.bpf_maxbufsize 2>/dev/null
        else
            ip link show "$IFACE" | head -1
        fi
        echo "load $(uptime)"
    } >"$DIR/node.txt" 2>&1
    cp "$cmds" "$DIR/cmds.sh" 2>/dev/null
    node_counters "$DIR" before "$IFACE"
    node_sampler "$DIR" "$secs" "$IFACE" & samplers="$samplers $!"
    node_top "$DIR" "$secs" & samplers="$samplers $!"
    node_probe "$secs" >"$DIR/probe.txt" 2>&1 & samplers="$samplers $!"
    while IFS= read -r line; do
        [ -n "$line" ] || continue
        bash -c "$line" &
        pids="$pids $!"
    done <"$cmds"
    for p in $pids; do
        wait "$p"
        echo "command pid $p exit $?" >>"$DIR/node.txt"
    done
    node_counters "$DIR" after "$IFACE"
    for p in $samplers; do kill "$p" 2>/dev/null; done
    # `top -l` and the perl probe are children of the killed subshells on
    # some shells; take them down by name within this folder's run.
    pkill -P $$ 2>/dev/null
    wait 2>/dev/null
    echo "node done $(date +%s)" >>"$DIR/node.txt"
}

if [ "${1:-}" = --node ]; then
    shift
    node_main "$@"
    exit 0
fi

# =====================================================================
# Analysis (Mac A, python3): every table from a folder.
# =====================================================================

analyze() { # DIR
    python3 "$(dirname "$SELF")/tr07-analyze.py" "$1"
}

# =====================================================================
# The driver (Mac A).
# =====================================================================

SMOKE=""
PHASES="1 2 3"
TAG=""
ANALYZE=""
while [ $# -gt 0 ]; do
    case "$1" in
        --smoke) SMOKE=yes; shift ;;
        --phase) PHASES="$2"; shift 2 ;;
        --analyze) ANALYZE="$2"; shift 2 ;;
        --tag) TAG="$2"; shift 2 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done
if [ -n "$ANALYZE" ]; then
    analyze "$ANALYZE"
    exit $?
fi

[ "$(hostname -s)" = ${LUNALUX_MAC_A} ] || { echo "tr07: run this on ${LUNALUX_MAC_A}" >&2; exit 2; }

# TR-09's phases name their folder tr09- unless told otherwise.
if [ -z "$TAG" ]; then
    case " $PHASES " in *" 1 "*|*" 1b "*|*" 2 "*|*" 3 "*) TAG=tr07 ;; *) TAG=tr09 ;; esac
fi
if [ -n "$SMOKE" ]; then
    # TR09_SMOKE_P4_SECS: a longer smoke wall, so the far receiver (which
    # stops 15 s before the wall) gets to run.
    P1_SECS=10; P2_SECS=10; P3_SECS=10; P4_SECS=${TR09_SMOKE_P4_SECS:-10}; P5_SECS=10; COOL_SECS=10
else
    P1_SECS=45; P2_SECS=300
    # 30 minutes, the brief's longest: the receiver starts ~3 s before the
    # sender and is given 8 s more, so the whole run is 1800 s.
    P3_SECS=1792
    # TR-09: the wall for 1770 s, its tile senders for 30 s more: 30 minutes.
    P4_SECS=1770
    P5_SECS=1792
    # 15 minutes idle before each TR-09 run.
    COOL_SECS=900
fi

ROOT="$(cd "$(dirname "$SELF")/.." && pwd)"
MAIN_CHECKOUT="$(dirname "$(git -C "$ROOT" rev-parse --path-format=absolute --git-common-dir)")"
STAMP="$(date +%Y%m%d-%H%M%S)"
OUT="$MAIN_CHECKOUT/fixtures/validation/$TAG-$STAMP$([ -z "$SMOKE" ] || echo -smoke)"
REMOTE_BASE="tr07-scratch/$STAMP"
mkdir -p "$OUT" || exit 1
PROGRESS="$OUT/progress.txt"
SSH=(ssh -o BatchMode=yes -o ConnectTimeout=5 -o ServerAliveInterval=15)
HOSTS="${LUNALUX_MAC_A} ${LUNALUX_MAC_B} ${LUNALUX_LINUX}"

say() { echo "$(date '+%Y-%m-%d %H:%M:%S') $*" | tee -a "$PROGRESS"; }

host_iface() {
    case "$1" in ${LUNALUX_MAC_A}) echo "$LUNALUX_MAC_A_IFACE" ;; ${LUNALUX_MAC_B}) echo "$LUNALUX_MAC_B_IFACE" ;; ${LUNALUX_LINUX}) echo "$LUNALUX_LINUX_IFACE" ;; esac
}
# The installed binaries, as an expression the host's own shell expands.
host_bin() {
    case "$1" in
        ${LUNALUX_MAC_A}|${LUNALUX_MAC_B}) echo '$HOME/Applications/LunaLux/bin' ;;
        ${LUNALUX_LINUX}) echo '$HOME/.local/bin' ;;
    esac
}
on_host() { # HOST CMD — CMD is a shell string
    if [ "$1" = ${LUNALUX_MAC_A} ]; then bash -c "$2"; else "${SSH[@]}" "$1" "$2" </dev/null; fi
}

# ---------------------------------------------------------------------
# Foreign builds on Mac A, watched for the whole script: a line in
# foreign.log each time one is seen, and the last time in .foreign-last.
# Seeded with the start time, so "10 quiet minutes" is 10 minutes this
# script actually watched.
# ---------------------------------------------------------------------
foreign_now() {
    ps -axo pid=,comm= | awk '{n = $2; sub(".*/", "", n)}
        n == "cargo" || n == "rustc" || n ~ /nextest/ || n == "cargo-nextest" {print $1, n}'
}
date +%s >"$OUT/.foreign-last"
(
    while :; do
        f=$(foreign_now)
        if [ -n "$f" ]; then
            now=$(date +%s)
            echo "$now $(echo "$f" | tr '\n' ' ')" >>"$OUT/foreign.log"
            echo "$now" >"$OUT/.foreign-last"
        fi
        sleep 5
    done
) &
WATCHER=$!

LOCK_HELD=""
cleanup() {
    kill "$WATCHER" 2>/dev/null
    [ -z "$LOCK_HELD" ] || gate_lock_release
    [ -z "${BRAIN_LOCK:-}" ] || brain_unlock
    for h in ${LUNALUX_MAC_B} ${LUNALUX_LINUX}; do
        "${SSH[@]}" "$h" "rm -rf ~/$REMOTE_BASE; rmdir ~/tr07-scratch 2>/dev/null" </dev/null 2>/dev/null
    done
}
trap cleanup EXIT
trap 'say "tr07: interrupted"; exit 130' INT TERM

# shellcheck source=lib-gate-lock.sh
source "$ROOT/scripts/lib-gate-lock.sh"

load1() { sysctl -n vm.loadavg | awk '{print $2}'; }
batt_temp() {
    ioreg -rc AppleSmartBattery -d1 2>/dev/null | awk '/^ *"Temperature" =/ {printf "%.1f", $3 / 100}'
}

# ---------------------------------------------------------------------
# Preflight: MTUs, the don't-fragment pings, what each engine says is on
# air, Mac A's Connections, and any wall/Viewer/OBS open.
# ---------------------------------------------------------------------
PAIRS_OK=""
preflight() {
    local d="$OUT/preflight" h a b
    mkdir -p "$d"
    say "preflight: MTUs and don't-fragment pings"
    {
        echo "${LUNALUX_MAC_A} en5: $(ifconfig en5 | awk '/mtu/ {print $NF; exit}')"
        echo "${LUNALUX_MAC_B} en0: $("${SSH[@]}" ${LUNALUX_MAC_B} "ifconfig en0 | awk '/mtu/ {print \$NF; exit}'" </dev/null)"
        echo "${LUNALUX_LINUX} ens6: $("${SSH[@]}" ${LUNALUX_LINUX} "cat /sys/class/net/ens6/mtu" </dev/null)"
    } >"$d/mtu.txt"
    cat "$d/mtu.txt" >>"$PROGRESS"
    # From the Linux box a full 9000-byte packet (the reply is as large); from a
    # Mac 8184, the most macOS's ping can send (net.inet.raw.maxdgram 8192).
    : >"$d/pings.txt"
    for pair in "${LUNALUX_LINUX} ${LUNALUX_MAC_A} ${LUNALUX_MAC_A_MEDIA_IP}" "${LUNALUX_LINUX} ${LUNALUX_MAC_B} ${LUNALUX_MAC_B_MEDIA_IP}" \
                "${LUNALUX_MAC_A} ${LUNALUX_LINUX} ${LUNALUX_LINUX_MEDIA_IP}" "${LUNALUX_MAC_A} ${LUNALUX_MAC_B} ${LUNALUX_MAC_B_MEDIA_IP}" \
                "${LUNALUX_MAC_B} ${LUNALUX_LINUX} ${LUNALUX_LINUX_MEDIA_IP}" "${LUNALUX_MAC_B} ${LUNALUX_MAC_A} ${LUNALUX_MAC_A_MEDIA_IP}"; do
        set -- $pair
        if [ "$1" = ${LUNALUX_LINUX} ]; then
            a=$(on_host "$1" "ping -M do -s 8972 -c 3 -W 2 $3 2>&1 | tail -2")
        else
            a=$(on_host "$1" "ping -D -s 8184 -c 3 -t 5 $3 2>&1 | tail -2")
        fi
        echo "$1 -> $2: $a" | tr '\n' ' ' >>"$d/pings.txt"
        echo >>"$d/pings.txt"
        case "$a" in *" 3 received"*|*" 3 packets received"*) PAIRS_OK="$PAIRS_OK $1>$2" ;; esac
    done
    cat "$d/pings.txt" >>"$PROGRESS"
    say "preflight: pairs passing:$PAIRS_OK"
}
pair_ok() { case " $PAIRS_OK " in *" $1>$2 "*) return 0 ;; esac; return 1; }

# What is on the bench. Stops a LunaLux pattern row that is sending
# through its own engine; unpatches a converter input that is receiving
# through Mac A's engine, one request, never repeated; records a wall,
# Viewer or OBS and marks that machine's runs disturbed.
bench_check() { # TAG
    local d="$OUT/bench-$1" h
    mkdir -p "$d"
    for h in $HOSTS; do
        on_host "$h" "curl -s -m 3 http://127.0.0.1:7810/api/v1/status" >"$d/$h-status.json" 2>/dev/null
        # The bracket keeps the grep (and the shell running it) out of
        # its own answer.
        on_host "$h" "ps -axo pid=,command= 2>/dev/null || ps -eo pid=,args=" 2>/dev/null |
            grep -E '[l]unalux-(multiview|viewer|pattern|probe)|[v]iewer-dev|[O]BS\.app|[o]bs-studio|/[o]bs( |$)' \
            >"$d/$h-procs.txt"
    done
    curl -s -m 5 http://127.0.0.1:7810/api/v1/connections >"$d/connections.json" 2>/dev/null
    python3 - "$d" "$HOSTS" >"$d/actions.txt" 2>&1 <<'EOF'
import json, os, re, sys, subprocess
d, hosts = sys.argv[1], sys.argv[2].split()
ssh = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5"]
def post(host, path, body):
    cmd = f"curl -s -m 5 -X POST -H 'Content-Type: application/json' -d '{json.dumps(body)}' http://127.0.0.1:7810{path}"
    argv = ["bash", "-c", cmd] if host == os.environ["LUNALUX_MAC_A"] else ssh + [host, cmd]
    return subprocess.run(argv, capture_output=True, text=True, stdin=subprocess.DEVNULL).stdout.strip()
for h in hosts:
    try:
        on_air = json.load(open(f"{d}/{h}-status.json")).get("on_air", {})
    except Exception as e:
        print(f"{h}: status unreadable ({e})"); continue
    print(f"{h}: on_air sending={on_air.get('sending')} receiving={on_air.get('receiving')}")
    stopped = []
    for name in on_air.get("sending") or []:
        m = re.search(r"Pattern (\d+)", str(name))
        if m:
            row = int(m.group(1)) - 1
            print(f"  STOPPED {h} pattern row {row + 1}: {post(h, '/api/v1/demo/stop', {'sender': row})}")
            stopped.append(f"Pattern {row + 1}")
        else:
            print(f"  FOUND sending, not a pattern row, left alone: {name}")
    for name in on_air.get("receiving") or []:
        print(f"  FOUND receiving (left alone, runs on {h} disturbed): {name}")
        print(f"DISTURB {h}")
    procs = open(f"{d}/{h}-procs.txt").read().strip().splitlines()
    for p in procs:
        if "tr07" in p:
            continue
        # TR-09: the row just stopped above was listed before it stopped.
        if any(f"· {s} " in p + " " for s in stopped):
            print(f"  (its process, stopping with the row: {p[:120]})")
            continue
        print(f"  FOUND process (left alone, runs on {h} disturbed): {p}")
        print(f"DISTURB {h}")
try:
    conns = json.load(open(f"{d}/connections.json"))
except Exception as e:
    print(f"connections unreadable ({e})"); sys.exit()
for n in conns.get("nodes", []):
    for dev in n.get("devices", []):
        for dst in dev.get("destinations", []):
            if dst.get("receiving") or dst.get("source"):
                if n.get("key", "").startswith("LunaLux"):
                    print(f"  FOUND LunaLux receiver patched: {n['key']} {dst.get('name')}")
                    continue
                body = {"node": n["key"], "receiver": dst["id"]}
                print(f"  UNPATCHED (one request) {n['key']} {dst.get('name')}: "
                      f"{post(os.environ['LUNALUX_MAC_A'], '/api/v1/connections/unpatch', body)}")
print("bench check done")
EOF
    local line
    while read -r line; do
        case "$line" in DISTURB\ *) touch "$OUT/.disturbed-${line#DISTURB }" ;; esac
    done <"$d/actions.txt"
    grep -v '^DISTURB' "$d/actions.txt" | sed "s/^/  /" >>"$PROGRESS"
}

# Anything of ours still running anywhere, after a run: written down and
# killed. Ours means its command line says tr07 (every name, path and log
# of this script's does).
leftovers() { # RUNDIR
    local h found
    for h in $HOSTS; do
        if [ "$h" = ${LUNALUX_LINUX} ]; then
            found=$(on_host "$h" "pgrep -fa 'lunalux-(pattern|probe|multiview|viewer)' | grep -E 'tr0[79]'")
        else
            found=$(on_host "$h" "pgrep -fl 'lunalux-(pattern|probe|multiview|viewer)' | grep -E 'tr0[79]'")
        fi
        if [ -n "$found" ]; then
            echo "$h: $found" >>"$1/leftovers.txt"
            say "LEFTOVER on $h, killed: $(echo "$found" | head -3 | tr '\n' ' ')"
            on_host "$h" "pkill -KILL -f 'lunalux-(pattern|probe|multiview|viewer).*tr0[79]'"
        fi
    done
}

# ---------------------------------------------------------------------
# Starting nodes. Each host in a run gets its own folder (fetched back
# into RUNDIR/<host>), its own samplers, and the commands written for it.
# Mac B's node runs inside this ssh session for the whole run.
# ---------------------------------------------------------------------
NODE_PIDS=""
NODE_REMOTES=""
start_node() { # RUNDIR HOST SECS CMDFILE
    local rd=$1 h=$2 secs=$3 cmds=$4 ifc rdir
    ifc=$(host_iface "$h")
    if [ "$h" = ${LUNALUX_MAC_A} ]; then
        mkdir -p "$rd/$h"
        cp "$rd"/sdp/*.sdp "$rd/$h/" 2>/dev/null
        bash "$SELF" --node "$rd/$h" "$secs" "$ifc" "$cmds" >"$rd/$h.node.log" 2>&1 &
    else
        rdir="$REMOTE_BASE/$(basename "$rd")-$h"
        "${SSH[@]}" "$h" "mkdir -p ~/$rdir" </dev/null || return 1
        scp -q "$cmds" "$h:$rdir/cmds.sh" || return 1
        ls "$rd"/sdp/*.sdp >/dev/null 2>&1 && scp -q "$rd"/sdp/*.sdp "$h:$rdir/"
        "${SSH[@]}" "$h" "bash ~/$REMOTE_BASE/tr07-jumbo-runs.sh --node ~/$rdir $secs $ifc ~/$rdir/cmds.sh" \
            >"$rd/$h.node.log" 2>&1 </dev/null &
        NODE_REMOTES="$NODE_REMOTES $h:$rdir"
    fi
    NODE_PIDS="$NODE_PIDS $!"
}
finish_nodes() { # RUNDIR
    local p r h rdir
    for p in $NODE_PIDS; do wait "$p"; done
    for r in $NODE_REMOTES; do
        h=${r%%:*}; rdir=${r#*:}
        scp -q -r "$h:$rdir" "$1/$h" || say "fetch from $h failed"
        "${SSH[@]}" "$h" "rm -rf ~/$rdir" </dev/null
    done
    NODE_PIDS=""; NODE_REMOTES=""
}

# A pattern's command line. NAME has no spaces; it names the files.
pattern_cmd() { # HOST SIZE RATE DEST BUDGET NAME SECS EXTRA IFACE-OVERRIDE
    local ifc=${9:-'$IFACE'}
    echo "\"\$BIN/lunalux-pattern\" bars --size $2 --rate $3 --dest $4 --iface $ifc --no-nmos --name tr07-$6 --payload-budget $5 --duration $7 --interval 1 --json --log \"\$DIR/tx-$6.jsonl\" --sdp-out \"\$DIR/tx-$6.sdp\" $8 >\"\$DIR/tx-$6.out\" 2>\"\$DIR/tx-$6.err\""
}
# Its SDP, written by the sending machine without sending a packet.
pattern_sdp() { # HOST SIZE RATE DEST BUDGET NAME EXTRA IFACE OUTFILE
    on_host "$1" "\"$(host_bin "$1")/lunalux-pattern\" bars --size $2 --rate $3 --dest $4 --iface $8 --no-nmos --name tr07-$6 --payload-budget $5 $7 --sdp-only --sdp-out -" >"$9" 2>"$9.err"
    grep -q '^m=video' "$9"
}
probe_cmd() { # SDPNAME SECS NAME IFACE-OVERRIDE
    local ifc=${4:-'$IFACE'}
    echo "\"\$BIN/lunalux-probe\" live \"\$DIR/$1\" --iface $ifc --duration $2 --interval 1 --json --no-audio --log \"\$DIR/rx-$3.jsonl\" >\"\$DIR/rx-$3.out\" 2>\"\$DIR/rx-$3.err\""
}

# Machine state at a run's start (Mac A's probe, battery, load).
run_meta() { # RUNDIR KEY VALUE…
    local rd=$1; shift
    echo "$*" >>"$rd/meta.txt"
}

IDLE_PROBE=""
cool_down() { # RUNDIR — the probe back within 15 % of its idle reading
    local rd=$1 start now p limit
    start=$(date +%s)
    limit=$(awk -v b="$IDLE_PROBE" 'BEGIN {printf "%.1f", b * 1.15}')
    while :; do
        p=$(probe_once)
        now=$(date +%s)
        if awk -v p="$p" -v l="$limit" 'BEGIN {exit !(p <= l)}'; then
            run_meta "$rd" "cooled_s $((now - start)) probe_start_ms $p idle_ms $IDLE_PROBE warm no"
            say "cool: probe $p ms (idle $IDLE_PROBE, limit $limit) after $((now - start)) s"
            return 0
        fi
        if [ $((now - start)) -ge 1800 ]; then
            run_meta "$rd" "cooled_s $((now - start)) probe_start_ms $p idle_ms $IDLE_PROBE warm yes"
            say "cool: still warm after 30 min (probe $p ms, limit $limit); running warm"
            return 0
        fi
        [ $(((now - start) % 300)) -lt 35 ] && [ $((now - start)) -ge 35 ] &&
            say "cool: waiting, probe $p ms (limit $limit), $((now - start)) s"
        sleep 30
    done
}

wait_quiet() { # RUNDIR — 10 minutes without a build, load under 3
    local rd=$1 start now last l
    start=$(date +%s)
    local next_say=$((start + 300))
    while :; do
        now=$(date +%s)
        last=$(cat "$OUT/.foreign-last")
        l=$(load1)
        if [ $((now - last)) -ge 600 ] && awk -v l="$l" 'BEGIN {exit !(l < 3)}'; then
            run_meta "$rd" "quiet_wait_s $((now - start)) load1_start $l"
            [ $((now - start)) -lt 5 ] || say "quiet after $((now - start)) s (load $l)"
            return 0
        fi
        if [ $((now - start)) -ge 10800 ]; then
            run_meta "$rd" "quiet_wait_s $((now - start)) load1_start $l not_quiet_after_3h"
            touch "$rd/.disturbed"
            say "not quiet after 3 hours (last build $((now - last)) s ago, load $l); running anyway, disturbed"
            return 0
        fi
        if [ "$now" -ge "$next_say" ]; then
            say "waiting for quiet: last build $((now - last)) s ago, load $l ($((now - start)) s waited)"
            next_say=$((now + 300))
        fi
        sleep 10
    done
}

# Everything a phase 2/3 run needs before it may start on Mac A.
settle() { # RUNDIR
    local rd=$1
    if [ -n "$SMOKE" ]; then
        run_meta "$rd" "smoke: no quiet wait, no cooling; probe_start_ms $(probe_once) idle_ms $IDLE_PROBE load1_start $(load1)"
        return 0
    fi
    while :; do
        wait_quiet "$rd"
        cool_down "$rd"
        gate_lock_acquire
        LOCK_HELD=yes
        trap cleanup EXIT
        if [ -z "$(foreign_now)" ]; then break; fi
        say "a build started while cooling; waiting again"
        gate_lock_release; LOCK_HELD=""
    done
    run_meta "$rd" "gate_lock held"
}
unsettle() {
    if [ -n "$LOCK_HELD" ]; then gate_lock_release; LOCK_HELD=""; trap cleanup EXIT; fi
}
# Were builds seen on Mac A between two times?
foreign_between() { # FROM TO
    [ -f "$OUT/foreign.log" ] || return 1
    awk -v a="$1" -v b="$2" '$1 >= a && $1 <= b {found = 1} END {exit !found}' "$OUT/foreign.log"
}

run_begin() { # RUNDIR LABEL
    mkdir -p "$1/sdp"
    run_meta "$1" "label $2"
    run_meta "$1" "begin $(date +%s) $(date '+%Y-%m-%d %H:%M:%S')"
    run_meta "$1" "${LUNALUX_MAC_A} battery_c $(batt_temp) load1 $(load1)"
}
run_end() { # RUNDIR START
    local rd=$1 now h
    now=$(date +%s)
    run_meta "$rd" "measure_start $2 $(date -r "$2" '+%Y-%m-%d %H:%M:%S')"
    run_meta "$rd" "end $now $(date '+%Y-%m-%d %H:%M:%S') length_s $((now - $2))"
    if foreign_between "$2" "$now"; then
        run_meta "$rd" "foreign_builds yes"
        touch "$rd/.disturbed"
    else
        run_meta "$rd" "foreign_builds no"
    fi
    for h in $HOSTS; do
        [ -e "$OUT/.disturbed-$h" ] && [ -d "$rd/$h" ] && { run_meta "$rd" "disturbed_by_bench $h"; touch "$rd/.disturbed"; }
    done
    [ -e "$rd/.disturbed" ] && run_meta "$rd" "disturbed yes"
    leftovers "$rd"
}

# ---------------------------------------------------------------------
# Phase 1: a sender and a receiver, 1208 against 8000.
# ---------------------------------------------------------------------
p1_run() { # NAME SENDER RECEIVER SIZE RATE BUDGET DEST [loopback]
    local name=$1 tx=$2 rx=$3 size=$4 rate=$5 budget=$6 dest=$7 lo=${8:-}
    local rd="$OUT/p1-$name-$budget" start txif rxif
    if [ -z "$lo" ] && ! pair_ok "$tx" "$rx"; then
        say "p1 $name $budget: SKIPPED, $tx -> $rx failed the jumbo ping"
        return
    fi
    run_begin "$rd" "phase 1 $name payload $budget"
    run_meta "$rd" "probe_start_ms $(probe_once) idle_ms $IDLE_PROBE"
    txif=$(host_iface "$tx"); rxif=$(host_iface "$rx")
    [ -z "$lo" ] || { txif=lo0; rxif=lo0; }
    if ! pattern_sdp "$tx" "$size" "$rate" "$dest" "$budget" "tx" "" "$txif" "$rd/sdp/rx.sdp"; then
        say "p1 $name $budget: FAILED, no SDP from $tx: $(head -3 "$rd/sdp/rx.sdp.err")"
        return
    fi
    run_meta "$rd" "sdp $(grep -o 'MAXUDP=[0-9]*' "$rd/sdp/rx.sdp" || echo 'no MAXUDP')"
    local secs=$P1_SECS
    probe_cmd rx.sdp $((secs + 8)) rx "$([ -z "$lo" ] || echo lo0)" >"$rd/cmds-rx.sh"
    { echo "sleep 3; $(pattern_cmd "$tx" "$size" "$rate" "$dest" "$budget" tx "$secs" "" "$([ -z "$lo" ] || echo lo0)")"; } >"$rd/cmds-tx.sh"
    start=$(date +%s)
    say "p1 $name $budget: start ($tx -> $rx, ${size}@$rate, ${secs}s)"
    if [ "$tx" = "$rx" ]; then
        cat "$rd/cmds-rx.sh" "$rd/cmds-tx.sh" >"$rd/cmds-both.sh"
        start_node "$rd" "$tx" $((secs + 10)) "$rd/cmds-both.sh"
    else
        start_node "$rd" "$rx" $((secs + 10)) "$rd/cmds-rx.sh"
        start_node "$rd" "$tx" $((secs + 10)) "$rd/cmds-tx.sh"
    fi
    finish_nodes "$rd"
    run_end "$rd" "$start"
    say "p1 $name $budget: end — $(tail -n 1 "$rd/$tx/tx-tx.out" 2>/dev/null | cut -c1-160)"
}

phase1() {
    say "=== phase 1: what a sender saves (${P1_SECS}s each)"
    bench_check p1
    local b
    for b in 1208 8000; do p1_run pr-to-lb-1080p60 ${LUNALUX_MAC_A} ${LUNALUX_MAC_B} 1920x1080 60 "$b" 239.20.29.1:5004; done
    for b in 1208 8000; do p1_run lb-to-pr-1080p60 ${LUNALUX_MAC_B} ${LUNALUX_MAC_A} 1920x1080 60 "$b" 239.20.29.2:5004; done
    for b in 1208 8000; do p1_run tb-to-lb-1080p60 ${LUNALUX_LINUX} ${LUNALUX_MAC_B} 1920x1080 60 "$b" 239.20.29.3:5004; done
    for b in 1208 8000; do p1_run tb-to-lb-2160p30 ${LUNALUX_LINUX} ${LUNALUX_MAC_B} 3840x2160 30 "$b" 239.20.29.4:5004; done
    for b in 1208 8000; do p1_run pr-loopback-2160p60 ${LUNALUX_MAC_A} ${LUNALUX_MAC_A} 3840x2160 60 "$b" 127.0.0.1:5040 loopback; done
    phase1b
    say "=== phase 1 done"
}

# the Linux box as the receiver: the Linux socket path, the one receive path
# the rows above leave out.
phase1b() {
    local b
    for b in 1208 8000; do p1_run lb-to-tb-1080p60 ${LUNALUX_MAC_B} ${LUNALUX_LINUX} 1920x1080 60 "$b" 239.20.29.11:5004; done
}

# ---------------------------------------------------------------------
# Phase 2: the wall on Mac A, fed by patterns.
# ---------------------------------------------------------------------
p2_run() { # RUN BUDGET RATE [attempt]
    local run=$1 budget=$2 rate=$3 attempt=${4:-1} rd start secs=$P2_SECS
    rd="$OUT/p2-$run-$budget-$rate"
    [ "$attempt" = 1 ] || rd="$rd-repeat"
    if ! pair_ok ${LUNALUX_LINUX} ${LUNALUX_MAC_A} || ! pair_ok ${LUNALUX_MAC_B} ${LUNALUX_MAC_A}; then
        say "p2 $run: SKIPPED, a sender -> ${LUNALUX_MAC_A} pair failed the jumbo ping"
        return
    fi
    run_begin "$rd" "phase 2 run $run payload $budget rate $rate attempt $attempt"
    settle "$rd"
    # The tiles: the Linux box's two 1080p60, Mac B's two 720p60.
    pattern_sdp ${LUNALUX_LINUX} 1920x1080 60 239.20.29.5:5004 "$budget" tb1 "" ens6 "$rd/sdp/tile1.sdp" &&
        pattern_sdp ${LUNALUX_LINUX} 1920x1080 60 239.20.29.6:5004 "$budget" tb2 "" ens6 "$rd/sdp/tile2.sdp" &&
        pattern_sdp ${LUNALUX_MAC_B} 1280x720 60 239.20.29.7:5004 "$budget" lb1 "" en0 "$rd/sdp/tile3.sdp" &&
        pattern_sdp ${LUNALUX_MAC_B} 1280x720 60 239.20.29.8:5004 "$budget" lb2 "" en0 "$rd/sdp/tile4.sdp" ||
        { say "p2 $run: FAILED, a tile's SDP did not come"; unsettle; return; }
    run_meta "$rd" "sdp $(grep -ho 'MAXUDP=[0-9]*' "$rd"/sdp/tile?.sdp | tr '\n' ' ')"
    # The senders outlast the wall on both ends, so it never sees them
    # start or stop.
    local tsecs=$((secs + 30))
    { pattern_cmd ${LUNALUX_LINUX} 1920x1080 60 239.20.29.5:5004 "$budget" tb1 "$tsecs" ""
      pattern_cmd ${LUNALUX_LINUX} 1920x1080 60 239.20.29.6:5004 "$budget" tb2 "$tsecs" ""; } >"$rd/cmds-${LUNALUX_LINUX}.sh"
    { pattern_cmd ${LUNALUX_MAC_B} 1280x720 60 239.20.29.7:5004 "$budget" lb1 "$tsecs" ""
      pattern_cmd ${LUNALUX_MAC_B} 1280x720 60 239.20.29.8:5004 "$budget" lb2 "$tsecs" ""; } >"$rd/cmds-${LUNALUX_MAC_B}.sh"
    start=$(date +%s)
    say "p2 $run ($budget, $rate rate): start, ${secs}s"
    start_node "$rd" ${LUNALUX_LINUX} $((tsecs + 5)) "$rd/cmds-${LUNALUX_LINUX}.sh"
    start_node "$rd" ${LUNALUX_MAC_B} $((tsecs + 5)) "$rd/cmds-${LUNALUX_MAC_B}.sh"
    sleep 5
    # Mac A's own once-a-second record beside r44's: en5 per second
    # (packets that never reached it, per 30 s), the load, the wall's RSS.
    mkdir -p "$rd/${LUNALUX_MAC_A}"
    node_sampler "$rd/${LUNALUX_MAC_A}" $((secs + 15)) en5 &
    local smp=$!
    (
        end=$(($(date +%s) + secs + 15))
        while [ "$(date +%s)" -lt "$end" ]; do
            echo "$(date +%s) $(ps -axo rss=,comm= | awk '/lunalux-multiview/ {print $1; exit}')"
            sleep 5
        done
    ) >"$rd/${LUNALUX_MAC_A}/wall-rss.txt" 2>&1 &
    local rss=$!
    local args=(--sdp-dir "$rd/sdp" --no-patterns --out "$rd/wall" --duration "$secs"
                --iface en5 --resend-dest 239.20.29.9:20000)
    [ "$rate" = full ] || args+=(--rate "$rate")
    bash "$ROOT/scripts/r44-wall-loss.sh" "${args[@]}" >"$rd/r44.txt" 2>&1
    sleep 3
    kill "$smp" "$rss" 2>/dev/null
    finish_nodes "$rd"
    unsettle
    run_end "$rd" "$start"
    say "p2 $run: end — per-tile loss $(grep -o '([ 0-9.]*%)' "$rd/r44.txt" | head -4 | tr -d '( )' | tr '\n' ' ')"
    if [ -e "$rd/.disturbed" ] && [ "$attempt" = 1 ] && [ -z "$SMOKE" ] &&
        grep -q foreign_builds\ yes "$rd/meta.txt"; then
        say "p2 $run was disturbed by a build; repeating once"
        p2_run "$run" "$budget" "$rate" 2
    fi
}

phase2() {
    say "=== phase 2: the wall on ${LUNALUX_MAC_A}, fed by jumbo (${P2_SECS}s each)"
    bench_check p2
    p2_run A 1208 full
    p2_run B 8000 full
    p2_run C 8000 half
    say "=== phase 2 done"
}

# ---------------------------------------------------------------------
# Phase 3: does the throttle move? Mac A sends, Mac B receives.
# ---------------------------------------------------------------------
p3_run() { # RUN BUDGET [attempt]
    local run=$1 budget=$2 attempt=${3:-1} rd start secs=$P3_SECS
    rd="$OUT/p3-$run-$budget"
    [ "$attempt" = 1 ] || rd="$rd-repeat"
    if ! pair_ok ${LUNALUX_MAC_A} ${LUNALUX_MAC_B}; then
        say "p3 $run: SKIPPED, ${LUNALUX_MAC_A} -> ${LUNALUX_MAC_B} failed the jumbo ping"
        return
    fi
    run_begin "$rd" "phase 3 run $run payload $budget attempt $attempt"
    settle "$rd"
    pattern_sdp ${LUNALUX_MAC_A} 1920x1080 60 239.20.29.10:5004 "$budget" tx --moving en5 "$rd/sdp/rx.sdp" ||
        { say "p3 $run: FAILED, no SDP"; unsettle; return; }
    run_meta "$rd" "sdp $(grep -o 'MAXUDP=[0-9]*' "$rd/sdp/rx.sdp")"
    probe_cmd rx.sdp $((secs + 8)) rx >"$rd/cmds-rx.sh"
    echo "sleep 3; $(pattern_cmd ${LUNALUX_MAC_A} 1920x1080 60 239.20.29.10:5004 "$budget" tx "$secs" --moving)" >"$rd/cmds-tx.sh"
    start=$(date +%s)
    say "p3 $run ($budget): start, $((secs + 8))s"
    start_node "$rd" ${LUNALUX_MAC_B} $((secs + 10)) "$rd/cmds-rx.sh"
    start_node "$rd" ${LUNALUX_MAC_A} $((secs + 10)) "$rd/cmds-tx.sh"
    finish_nodes "$rd"
    unsettle
    run_end "$rd" "$start"
    say "p3 $run: end — $(tail -n 1 "$rd/${LUNALUX_MAC_A}/tx-tx.out" 2>/dev/null | cut -c1-160)"
    if [ -e "$rd/.disturbed" ] && [ "$attempt" = 1 ] && [ -z "$SMOKE" ] &&
        grep -q foreign_builds\ yes "$rd/meta.txt"; then
        say "p3 $run was disturbed by a build; repeating once"
        p3_run "$run" "$budget" 2
    fi
}

phase3() {
    say "=== phase 3: does the throttle move ($((P3_SECS + 8))s each)"
    bench_check p3
    p3_run D 1208
    p3_run E 8000
    say "=== phase 3 done"
}

# ---------------------------------------------------------------------
# TR-09: cooled by time, the other two machines quiet, the Linux box locked.
# ---------------------------------------------------------------------

# Builds on Mac B or the Linux box right now (their names, or nothing).
remote_builds() {
    local h b
    for h in ${LUNALUX_MAC_B} ${LUNALUX_LINUX}; do
        b=$(on_host "$h" "ps -axo comm= 2>/dev/null || ps -eo comm=" 2>/dev/null |
            awk '{n = $1; sub(".*/", "", n)} n == "cargo" || n == "rustc" || n ~ /nextest/ {print n}' |
            sort -u | tr '\n' ' ')
        [ -z "$b" ] || echo "$h: $b"
    done
}
# Every 30 s while a run lasts, into foreign-remote.log (run_end reads it).
REMOTE_WATCH=""
watch_remote() { # SECS
    (
        end=$(($(date +%s) + $1))
        while [ "$(date +%s)" -lt "$end" ]; do
            b=$(remote_builds)
            [ -z "$b" ] || echo "$(date +%s) $b" | tr '\n' ' ' >>"$OUT/foreign-remote.log"
            [ -z "$b" ] || echo >>"$OUT/foreign-remote.log"
            sleep 30
        done
    ) &
    REMOTE_WATCH=$!
}

# the Linux box's gate lock, held in an ssh session for the run (flock: it is
# released if the session dies), so no gate or other session's run starts
# beside its senders. Mac B is not locked: a Mac's lock is a directory
# that a dropped session would leave behind, blocking every later gate
# there. Its builds are watched instead.
BRAIN_LOCK=""
BRAIN_SLEEP=""
brain_lock() { # SECS LABEL
    local log="$OUT/.brain-lock.log"
    : >"$log"
    # A sleep of a length nothing else uses, so the unlock kills only it.
    BRAIN_SLEEP="$(($1 + 120)).909"
    "${SSH[@]}" ${LUNALUX_LINUX} "flock -w 1800 /tmp/lunalux-gate.lock sh -c 'echo \"TR-09 $2 (tr07-jumbo-runs.sh) since \$(date +%H:%M:%S)\" > /tmp/lunalux-gate.lock.info; echo held; exec sleep $BRAIN_SLEEP'" \
        >"$log" 2>&1 </dev/null &
    BRAIN_LOCK=$!
    local i
    for i in $(seq 1 1800); do
        grep -q held "$log" && return 0
        kill -0 "$BRAIN_LOCK" 2>/dev/null || break
        sleep 1
    done
    say "could not take ${LUNALUX_LINUX}'s gate lock; running without it"
    return 1
}
brain_unlock() {
    [ -n "$BRAIN_LOCK" ] || return 0
    kill "$BRAIN_LOCK" 2>/dev/null
    "${SSH[@]}" ${LUNALUX_LINUX} "pkill -u \$(id -u) -f '^sleep $BRAIN_SLEEP\$'; true" </dev/null
    BRAIN_LOCK=""
}

# Before a TR-09 run: Mac A quiet (wait_quiet), then 15 minutes idle
# holding its gate lock, then Mac B and the Linux box free of builds (up to
# 3 hours, then the run goes ahead disturbed). The probe and the battery
# are recorded at the start and the end of the idle time.
settle_time() { # RUNDIR
    local rd=$1 start b
    if [ -z "$SMOKE" ]; then
        wait_quiet "$rd"
    fi
    gate_lock_acquire
    LOCK_HELD=yes
    trap cleanup EXIT
    run_meta "$rd" "cool_by_time ${COOL_SECS}s from probe $(probe_once) ms battery $(batt_temp) C"
    say "idle ${COOL_SECS}s before the run (cooling by time)"
    sleep "$COOL_SECS"
    run_meta "$rd" "probe_start_ms $(probe_once) idle_ms $IDLE_PROBE battery_after_idle $(batt_temp)"
    start=$(date +%s)
    while b=$(remote_builds); [ -n "$b" ]; do
        if [ $(($(date +%s) - start)) -ge 10800 ]; then
            say "builds on the other machines after 3 hours ($b); running anyway, disturbed"
            touch "$rd/.disturbed"
            run_meta "$rd" "remote_builds_at_start $b"
            break
        fi
        [ $((($(date +%s) - start) % 300)) -lt 30 ] && say "waiting for builds elsewhere to end: $b"
        sleep 30
    done
    [ -n "$(foreign_now)" ] && { touch "$rd/.disturbed"; run_meta "$rd" "foreign_build_at_start yes"; }
    run_meta "$rd" "gate_lock held (${LUNALUX_MAC_A})"
}
remote_disturbed() { # RUNDIR FROM TO
    [ -f "$OUT/foreign-remote.log" ] || return 1
    awk -v a="$2" -v b="$3" '$1 >= a && $1 <= b {found = 1} END {exit !found}' "$OUT/foreign-remote.log"
}

# Phase 4: phase 2's wall at 8000 for 30 minutes, and a far receiver.
p4_run() { # RUN RATE
    local run=$1 rate=$2 budget=8000 rd start secs=$P4_SECS
    rd="$OUT/p4-$run-$budget-$rate"
    if ! pair_ok ${LUNALUX_LINUX} ${LUNALUX_MAC_A} || ! pair_ok ${LUNALUX_MAC_B} ${LUNALUX_MAC_A}; then
        say "p4 $run: SKIPPED, a sender -> ${LUNALUX_MAC_A} pair failed the jumbo ping"
        return
    fi
    run_begin "$rd" "TR-09 phase 4 run $run payload $budget rate $rate"
    settle_time "$rd"
    pattern_sdp ${LUNALUX_LINUX} 1920x1080 60 239.20.29.17:5004 "$budget" tb1 "" ens6 "$rd/sdp/tile1.sdp" &&
        pattern_sdp ${LUNALUX_LINUX} 1920x1080 60 239.20.29.18:5004 "$budget" tb2 "" ens6 "$rd/sdp/tile2.sdp" &&
        pattern_sdp ${LUNALUX_MAC_B} 1280x720 60 239.20.29.19:5004 "$budget" lb1 "" en0 "$rd/sdp/tile3.sdp" &&
        pattern_sdp ${LUNALUX_MAC_B} 1280x720 60 239.20.29.20:5004 "$budget" lb2 "" en0 "$rd/sdp/tile4.sdp" ||
        { say "p4 $run: FAILED, a tile's SDP did not come"; unsettle; return; }
    run_meta "$rd" "sdp $(grep -ho 'MAXUDP=[0-9]*' "$rd"/sdp/tile?.sdp | tr '\n' ' ')"
    local tsecs=$((secs + 30))
    { pattern_cmd ${LUNALUX_LINUX} 1920x1080 60 239.20.29.17:5004 "$budget" tb1 "$tsecs" ""
      pattern_cmd ${LUNALUX_LINUX} 1920x1080 60 239.20.29.18:5004 "$budget" tb2 "$tsecs" ""; } >"$rd/cmds-${LUNALUX_LINUX}.sh"
    { pattern_cmd ${LUNALUX_MAC_B} 1280x720 60 239.20.29.19:5004 "$budget" lb1 "$tsecs" ""
      pattern_cmd ${LUNALUX_MAC_B} 1280x720 60 239.20.29.20:5004 "$budget" lb2 "$tsecs" ""; } >"$rd/cmds-${LUNALUX_MAC_B}.sh"
    brain_lock $((tsecs + 60)) "p4-$run"
    watch_remote $((tsecs + 15))
    start=$(date +%s)
    say "p4 $run (8000, $rate rate): start, ${secs}s"
    start_node "$rd" ${LUNALUX_LINUX} $((tsecs + 5)) "$rd/cmds-${LUNALUX_LINUX}.sh"
    start_node "$rd" ${LUNALUX_MAC_B} $((tsecs + 5)) "$rd/cmds-${LUNALUX_MAC_B}.sh"
    sleep 5
    mkdir -p "$rd/${LUNALUX_MAC_A}" "$rd/far-end"
    node_sampler "$rd/${LUNALUX_MAC_A}" $((secs + 15)) en5 &
    local smp=$!
    (
        end=$(($(date +%s) + secs + 15))
        while [ "$(date +%s)" -lt "$end" ]; do
            echo "$(date +%s) $(ps -axo rss=,comm= | awk '/lunalux-multiview/ {print $1; exit}')"
            sleep 5
        done
    ) >"$rd/${LUNALUX_MAC_A}/wall-rss.txt" 2>&1 &
    local rss=$!
    # The far end: once the wall has written its output's SDP, a LunaLux
    # receiver on the Linux box takes it until 15 s before the wall stops.
    (
        for i in $(seq 1 60); do [ -s "$rd/far-end/out.sdp" ] && break; sleep 1; done
        if [ -s "$rd/far-end/out.sdp" ]; then
            fdir="$REMOTE_BASE/$(basename "$rd")-far"
            "${SSH[@]}" ${LUNALUX_LINUX} "mkdir -p ~/$fdir" </dev/null &&
                scp -q "$rd/far-end/out.sdp" "${LUNALUX_LINUX}:$fdir/out.sdp" &&
                "${SSH[@]}" ${LUNALUX_LINUX} "\$HOME/.local/bin/lunalux-probe live ~/$fdir/out.sdp --iface ens6 --duration $((secs - 15 - i)) --interval 1 --json --log ~/$fdir/rx-far.jsonl" \
                    >"$rd/far-end/rx-far.out" 2>"$rd/far-end/rx-far.err" </dev/null
            scp -q "${LUNALUX_LINUX}:$fdir/rx-far.jsonl" "$rd/far-end/" 2>/dev/null
            "${SSH[@]}" ${LUNALUX_LINUX} "rm -rf ~/$fdir" </dev/null
        else
            echo "the wall wrote no output SDP in 60 s" >"$rd/far-end/rx-far.err"
        fi
    ) &
    local far=$!
    local args=(--sdp-dir "$rd/sdp" --no-patterns --out "$rd/wall" --duration "$secs"
                --iface en5 --resend-dest 239.20.29.21:20000 --resend-sdp "$rd/far-end/out.sdp")
    [ "$rate" = full ] || args+=(--rate "$rate")
    bash "$ROOT/scripts/r44-wall-loss.sh" "${args[@]}" >"$rd/r44.txt" 2>&1
    sleep 3
    kill "$smp" "$rss" 2>/dev/null
    wait "$far"
    finish_nodes "$rd"
    brain_unlock
    unsettle
    run_end "$rd" "$start"
    remote_disturbed "$rd" "$start" "$(date +%s)" && { run_meta "$rd" "remote_builds yes"; touch "$rd/.disturbed"; run_meta "$rd" "disturbed yes"; }
    say "p4 $run: end — per-tile loss $(grep -o '([ 0-9.]*%)' "$rd/r44.txt" | head -4 | tr -d '( )' | tr '\n' ' ')· far end: $(tail -n 1 "$rd/far-end/rx-far.out" 2>/dev/null | cut -c1-120)"
}

phase4() {
    say "=== phase 4 (TR-09): the wall at 8000 for 30 minutes (${P4_SECS}s each, ${COOL_SECS}s idle before)"
    bench_check p4
    p4_run F full
    p4_run G half
    say "=== phase 4 done"
}

# Phase 5: P-06's soak geometry. Mac A sends one moving 1080p60 to
# Mac B, and receives and shows two 1080p60 from Mac B in a viewer
# window. Every stream at the run's payload.
p5_run() { # RUN BUDGET
    local run=$1 budget=$2 rd start secs=$P5_SECS
    rd="$OUT/p5-$run-$budget"
    if ! pair_ok ${LUNALUX_MAC_A} ${LUNALUX_MAC_B} || ! pair_ok ${LUNALUX_MAC_B} ${LUNALUX_MAC_A}; then
        say "p5 $run: SKIPPED, ${LUNALUX_MAC_A} <-> ${LUNALUX_MAC_B} failed the jumbo ping"
        return
    fi
    run_begin "$rd" "TR-09 phase 5 run $run payload $budget"
    settle_time "$rd"
    pattern_sdp ${LUNALUX_MAC_A} 1920x1080 60 239.20.29.22:5004 "$budget" tx --moving en5 "$rd/sdp/rx.sdp" &&
        pattern_sdp ${LUNALUX_MAC_B} 1920x1080 60 239.20.29.23:5004 "$budget" v1 "" en0 "$rd/sdp/view1.sdp" &&
        pattern_sdp ${LUNALUX_MAC_B} 1920x1080 60 239.20.29.24:5004 "$budget" v2 "" en0 "$rd/sdp/view2.sdp" ||
        { say "p5 $run: FAILED, an SDP did not come"; unsettle; return; }
    run_meta "$rd" "sdp $(grep -ho 'MAXUDP=[0-9]*' "$rd"/sdp/*.sdp | tr '\n' ' ')"
    # Mac B: the receiver of Mac A's stream, and the two it sends.
    { probe_cmd rx.sdp $((secs + 8)) rx
      pattern_cmd ${LUNALUX_MAC_B} 1920x1080 60 239.20.29.23:5004 "$budget" v1 $((secs + 8)) ""
      pattern_cmd ${LUNALUX_MAC_B} 1920x1080 60 239.20.29.24:5004 "$budget" v2 $((secs + 8)) ""; } >"$rd/cmds-${LUNALUX_MAC_B}.sh"
    # Mac A: the viewer showing both (kept off NMOS by pointing it at
    # a node service that is not there), and its sender.
    { echo "sleep 2; \"\$BIN/lunalux-viewer-dev\" --sdp \"\$DIR/view1.sdp\" --sdp \"\$DIR/view2.sdp\" --iface \$IFACE --duration $((secs + 4)) --node-service-port 9 --page-port 7898 --log \"\$DIR/viewer-tr09.jsonl\" >\"\$DIR/viewer.out\" 2>\"\$DIR/viewer.err\""
      echo "sleep 3; $(pattern_cmd ${LUNALUX_MAC_A} 1920x1080 60 239.20.29.22:5004 "$budget" tx "$secs" --moving)"; } >"$rd/cmds-${LUNALUX_MAC_A}.sh"
    watch_remote $((secs + 15))
    start=$(date +%s)
    say "p5 $run ($budget): start, $((secs + 8))s"
    start_node "$rd" ${LUNALUX_MAC_B} $((secs + 10)) "$rd/cmds-${LUNALUX_MAC_B}.sh"
    start_node "$rd" ${LUNALUX_MAC_A} $((secs + 10)) "$rd/cmds-${LUNALUX_MAC_A}.sh"
    finish_nodes "$rd"
    unsettle
    run_end "$rd" "$start"
    remote_disturbed "$rd" "$start" "$(date +%s)" && { run_meta "$rd" "remote_builds yes"; touch "$rd/.disturbed"; run_meta "$rd" "disturbed yes"; }
    say "p5 $run: end — $(tail -n 1 "$rd/${LUNALUX_MAC_A}/tx-tx.out" 2>/dev/null | cut -c1-160)"
}

phase5() {
    say "=== phase 5 (TR-09): send and receive at once ($((P5_SECS + 8))s each, ${COOL_SECS}s idle before)"
    bench_check p5
    p5_run H 1208
    p5_run I 8000
    say "=== phase 5 done"
}

# ---------------------------------------------------------------------
say "tr07: start$([ -z "$SMOKE" ] || echo ' (smoke)'), phases $PHASES, folder $OUT"
say "tr07: build $(cat "$HOME/Applications/LunaLux/VERSION" 2>/dev/null), script $(git -C "$ROOT" describe --tags --always --dirty 2>/dev/null)"
for h in ${LUNALUX_MAC_B} ${LUNALUX_LINUX}; do
    "${SSH[@]}" "$h" "mkdir -p ~/$REMOTE_BASE" </dev/null && scp -q "$SELF" "$h:$REMOTE_BASE/tr07-jumbo-runs.sh" ||
        { say "tr07: cannot reach $h; stopping"; exit 1; }
done
preflight
if [ -z "$PAIRS_OK" ]; then
    say "tr07: no pair passed the jumbo ping; stopping"
    exit 1
fi
IDLE_PROBE=$(probe_once)
echo "$IDLE_PROBE" >"$OUT/idle-probe.txt"
say "tr07: first idle probe reading $IDLE_PROBE ms (load $(load1), battery $(batt_temp) C)"

for ph in $PHASES; do
    case "$ph" in
        1) phase1 ;;
        1b) say "=== phase 1b: ${LUNALUX_LINUX} receives (${P1_SECS}s each)"; bench_check p1b; phase1b ;;
        2) phase2 ;;
        3) phase3 ;;
        4) phase4 ;;
        5) phase5 ;;
    esac
done
bench_check end
say "tr07: all runs done; analysis in $OUT/analysis.txt"
analyze "$OUT" >"$OUT/analysis.txt" 2>&1
say "tr07: done"
