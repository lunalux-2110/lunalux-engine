#!/usr/bin/env bash
# LX-14 — the Linux box sends on time. One 45 s run of a lunalux-pattern
# sender on the Linux box, counted at the far end by lunalux-probe on Mac B.
#
# Run on Mac A. It drives the other two over ssh:
#
#   bash scripts/lx14-sender-runs.sh RUN [options]
#   bash scripts/lx14-sender-runs.sh --analyze DIR     # every run in DIR
#
# Options:
#   --bin DIR          the Linux box's binary folder (default ~/.local/bin)
#   --size WxH         (1920x1080)    --rate N  (60)    --budget N (1208)
#   --moving           re-render every frame
#   --secs N           the sender's --duration (45; nothing longer)
#   --dest G:P         (239.20.31.1:5004 — LX-14's own groups)
#   --governor G       set every core's cpufreq governor to G for the run,
#                      and put back what was there after (sudo -n)
#   --perf SECS        perf record the sender for SECS from +5 s (sudo -n)
#   Both need sudo on the Linux box that does not prompt; without it the run
#   refuses to start rather than ask for a password.
#   --perf-args "…"    extra `perf record` arguments (e.g. "-g --call-graph lbr")
#   --perf-callers     record call graphs and add perf-children.txt (who
#                      the time is spent under, not only where)
#   --local-rx         a probe on the Linux box too, listening to the stream
#                      (what the multicast loop costs the sender)
#   --no-remote-rx     no probe on Mac B
#   --pattern-args "…" appended to the pattern's command line
#   --env "K=V …"      the pattern's environment
#
# What a run leaves, under this checkout's
# fixtures/validation/lx14-<day>/<RUN>/:
#   the Linux box/  tx.jsonl tx.out (the pattern's --json closing line),
#               threads.txt (per-thread CPU ticks, once a second),
#               readback.txt (each thread's class and priority, as the
#               kernel reports it, at +3 s and +30 s), stat.txt, freq.txt,
#               engine.txt (the engine's threads: PTP-08's spin), node.txt,
#               perf.txt when asked
#   Mac B/   rx.out rx.jsonl
#
# Rules this keeps (the brief's): every sender has a --duration, groups
# are 239.20.31.x, --no-nmos, nothing toward a converter, and the run
# holds the Linux box's gate lock so no gate or build lands beside it.
# Mac B never runs python3 (Apple's stub opens a dialog there).
set -u

SELF="$0"
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib-fleet.sh" || exit 1
BRAIN=${LUNALUX_LINUX}
LABBRAT=${LUNALUX_MAC_B}
SSH=(ssh -o ConnectTimeout=10 -o BatchMode=yes)

# =====================================================================
# The node half (runs on the Linux box, as `--node DIR`, env from the driver)
# =====================================================================
node_main() {
    local dir=$1
    mkdir -p "$dir" && cd "$dir" || exit 1
    # shellcheck source=lib-gate-lock.sh
    source "$HOME/lunalux/engine/scripts/lib-gate-lock.sh"
    local t0
    t0=$(date +%s)
    gate_lock_acquire
    echo "lx14 $LX14_RUN on $(hostname) (LX-14 measuring)" >"$GATE_LOCK_INFO" 2>/dev/null
    echo "gate_lock_wait_s $(($(date +%s) - t0))" >node.txt

    # Root steps never prompt and never take a password from a pipe: they
    # need sudo the Linux box grants without asking (see the driver's check).
    as_root() { sudo -n "$@"; }

    # Global, not local: the EXIT trap runs after node_main has returned,
    # and a local would be gone by then (it was — 2026-09-30, the governor
    # stayed on `performance` after the run that set it).
    gov_saved=""
    restore() {
        if [ -n "$gov_saved" ]; then
            # Core by core, with cpupower: sudo-rs on the Linux box allows it
            # without a password and allows `tee` into /sys only with one.
            local c g
            while read -r c g; do
                as_root cpupower -c "${c#cpu}" frequency-set -g "$g" >/dev/null
            done <"$gov_saved"
            echo "governor restored: $(cat /sys/devices/system/cpu/cpu*/cpufreq/scaling_governor | sort | uniq -c | tr -s ' ')" >>node.txt
            gov_saved=""
        fi
        gate_lock_release
    }
    trap restore EXIT

    {
        echo "run $LX14_RUN"
        echo "start $(date -Is)"
        echo "bin $LX14_BIN"
        echo "caps $(getcap "$LX14_BIN/lunalux-pattern" 2>/dev/null | awk '{print $2}')"
        echo "rtprio_limit $(ulimit -r)"
        echo "governor_before $(cat /sys/devices/system/cpu/cpu*/cpufreq/scaling_governor | sort | uniq -c | tr -s ' ')"
        echo "rt_runtime_us $(cat /proc/sys/kernel/sched_rt_runtime_us)"
        echo "rmem_max $(cat /proc/sys/net/core/rmem_max) wmem_max $(cat /proc/sys/net/core/wmem_max)"
        echo "load $(cut -d' ' -f1-3 /proc/loadavg)"
        echo "engine_pid $(pgrep -x lunalux | head -1)"
    } >>node.txt

    if [ -n "${LX14_GOVERNOR:-}" ]; then
        gov_saved=$dir/governor-saved.txt
        local f
        for f in /sys/devices/system/cpu/cpu[0-9]*/cpufreq/scaling_governor; do
            echo "$(basename "$(dirname "$(dirname "$f")")") $(cat "$f")"
        done >"$gov_saved"
        as_root cpupower -c all frequency-set -g "$LX14_GOVERNOR" >/dev/null
        echo "governor_run $(cat /sys/devices/system/cpu/cpu*/cpufreq/scaling_governor | sort | uniq -c | tr -s ' ')" >>node.txt
        sleep 2
    fi

    local secs=$LX14_SECS rxpid="" samplers=""
    if [ -n "${LX14_LOCAL_RX:-}" ]; then
        "$HOME/.local/bin/lunalux-probe" live "$dir/tx.sdp" --iface ens6 --duration $((secs + 6)) \
            --interval 1 --json --no-audio --log "$dir/local-rx.jsonl" >local-rx.out 2>local-rx.err &
        rxpid=$!
        sleep 2
    fi

    # shellcheck disable=SC2086
    env ${LX14_ENV:-} "$LX14_BIN/lunalux-pattern" bars --size "$LX14_SIZE" --rate "$LX14_RATE" \
        --dest "$LX14_DEST" --iface ens6 --no-nmos --name "lx14-$LX14_RUN" \
        --payload-budget "$LX14_BUDGET" --duration "$secs" --interval 1 --json \
        --log "$dir/tx.jsonl" ${LX14_PATTERN_ARGS:-} >tx.out 2>tx.err &
    local pid=$!
    echo "pattern_pid $pid" >>node.txt
    local engine
    engine=$(pgrep -x lunalux | head -1)

    # Once a second: every thread's CPU ticks (pattern and engine), the
    # machine's /proc/stat line, and the cores' clocks.
    (
        while kill -0 "$pid" 2>/dev/null; do
            local now t
            now=$(date +%s.%N)
            for t in /proc/"$pid"/task/*; do
                echo "$now $(basename "$t") $(awk '{print $14, $15, $39}' "$t/stat" 2>/dev/null) $(cat "$t/comm" 2>/dev/null)"
            done >>threads.txt
            if [ -n "$engine" ]; then
                for t in /proc/"$engine"/task/*; do
                    echo "$now $(basename "$t") $(awk '{print $14, $15, $39}' "$t/stat" 2>/dev/null) $(cat "$t/comm" 2>/dev/null)"
                done >>engine.txt
            fi
            echo "$now $(grep '^cpu ' /proc/stat)" >>stat.txt
            echo "$now $(cat /sys/devices/system/cpu/cpu*/cpufreq/scaling_cur_freq | tr '\n' ' ')" >>freq.txt
            sleep 1
        done
    ) &
    samplers="$samplers $!"

    # The readback: what the kernel says each thread's class is, not what
    # anyone asked for (ADR 0011).
    ( sleep 3; { echo "# +3 s"; ps -L -o tid,cls,rtprio,pri,ni,psr,comm -p "$pid"; } >>readback.txt
      sleep 27; { echo "# +30 s"; ps -L -o tid,cls,rtprio,pri,ni,psr,comm -p "$pid"; } >>readback.txt ) &
    samplers="$samplers $!"

    if [ -n "${LX14_PERF:-}" ]; then
        (
            sleep 5
            # shellcheck disable=SC2086
            as_root perf record -F 1999 ${LX14_PERF_ARGS:-} -p "$pid" -o "$dir/perf.data" -- sleep "$LX14_PERF" \
                >perf-record.out 2>&1
            # root's file stays root's (no chown without a password), so
            # it is read as root too.
            as_root perf report -i "$dir/perf.data" --stdio --no-children --sort comm,dso,sym \
                --percent-limit 0.3 >perf.txt 2>perf-report.err
            as_root perf report -i "$dir/perf.data" --stdio --no-children --sort comm \
                >perf-threads.txt 2>/dev/null
            if [ -n "${LX14_PERF_CALLERS:-}" ]; then
                as_root perf report -i "$dir/perf.data" --stdio --children --sort sym \
                    --percent-limit 2 -g none >perf-children.txt 2>/dev/null
            fi
        ) &
        samplers="$samplers $!"
    fi

    wait "$pid"
    echo "pattern_exit $?" >>node.txt
    [ -n "$rxpid" ] && { wait "$rxpid"; echo "local_rx_exit $?" >>node.txt; }
    local p
    for p in $samplers; do wait "$p" 2>/dev/null; done
    rm -f "$dir/perf.data"
    echo "end $(date -Is)" >>node.txt
    echo "leftover $(pgrep -fa "lx14-$LX14_RUN" | grep -v -- --node | grep -c lunalux)" >>node.txt
}

if [ "${1:-}" = --node ]; then
    shift
    node_main "$@"
    exit 0
fi

# =====================================================================
# Analysis
# =====================================================================
if [ "${1:-}" = --analyze ]; then
    exec python3 "$(dirname "$SELF")/lx14-analyze.py" "${@:2}"
fi

# =====================================================================
# The driver (Mac A)
# =====================================================================
RUN=${1:?usage: lx14-sender-runs.sh RUN [options]}
shift
BIN='$HOME/.local/bin'
SIZE=1920x1080 RATE=60 BUDGET=1208 SECS=45 DEST=239.20.31.1:5004
GOVERNOR="" PERF="" PERF_ARGS="" PERF_CALLERS="" LOCAL_RX="" REMOTE_RX=yes PATTERN_ARGS="" PENV=""
while [ $# -gt 0 ]; do
    case "$1" in
        --bin) BIN=$2; shift 2 ;;
        --size) SIZE=$2; shift 2 ;;
        --rate) RATE=$2; shift 2 ;;
        --budget) BUDGET=$2; shift 2 ;;
        --moving) PATTERN_ARGS="$PATTERN_ARGS --moving"; shift ;;
        --secs) SECS=$2; shift 2 ;;
        --dest) DEST=$2; shift 2 ;;
        --governor) GOVERNOR=$2; shift 2 ;;
        --perf) PERF=$2; shift 2 ;;
        --perf-args) PERF_ARGS=$2; shift 2 ;;
        --perf-callers) PERF_CALLERS=yes; PERF_ARGS="$PERF_ARGS -g"; shift ;;
        --local-rx) LOCAL_RX=yes; shift ;;
        --no-remote-rx) REMOTE_RX=""; shift ;;
        --pattern-args) PATTERN_ARGS="$PATTERN_ARGS $2"; shift 2 ;;
        --env) PENV=$2; shift 2 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done
[ "$SECS" -le 45 ] || { echo "lx14: runs are 45 s at most" >&2; exit 2; }
case "$DEST" in 239.20.31.*) ;; *) echo "lx14: LX-14's groups are 239.20.31.x" >&2; exit 2 ;; esac

ROOT="$(cd "$(dirname "$SELF")/.." && pwd)"
OUT="$ROOT/fixtures/validation/lx14-$(date +%Y%m%d)/$RUN"
[ -e "$OUT" ] && { echo "lx14: $OUT exists; name the run differently" >&2; exit 2; }
mkdir -p "$OUT/${LUNALUX_LINUX}" "$OUT/${LUNALUX_MAC_B}"
REMOTE="lunalux/scratch/lx14/$RUN"
say() { echo "lx14 $RUN: $*" | tee -a "$OUT/driver.log"; }

if { [ -n "$GOVERNOR" ] || [ -n "$PERF" ]; } && ! "${SSH[@]}" "$BRAIN" "sudo -n true" </dev/null 2>/dev/null; then
    echo "lx14: --governor and --perf need sudo on $BRAIN without a password prompt (sudo -n); it has none"
    rm -rf "$OUT"; exit 2
fi
say "start $(date "+%F %T")"
"${SSH[@]}" "$BRAIN" "mkdir -p ~/$REMOTE" </dev/null || exit 1
scp -q "$SELF" "$BRAIN:lunalux/scratch/lx14/lx14-sender-runs.sh" || exit 1

# The SDP, written by the sender without sending a packet.
# shellcheck disable=SC2029
"${SSH[@]}" "$BRAIN" "$BIN/lunalux-pattern bars --size $SIZE --rate $RATE --dest $DEST --iface ens6 \
    --no-nmos --name lx14-$RUN --payload-budget $BUDGET $PATTERN_ARGS --sdp-only --sdp-out ~/$REMOTE/tx.sdp" \
    </dev/null >"$OUT/sdp.log" 2>&1
scp -q "$BRAIN:$REMOTE/tx.sdp" "$OUT/tx.sdp" || { say "no SDP"; cat "$OUT/sdp.log"; exit 1; }

RXPID=""
if [ -n "$REMOTE_RX" ]; then
    LB="lx14-scratch/$RUN"
    "${SSH[@]}" "$LABBRAT" "mkdir -p ~/$LB" </dev/null && scp -q "$OUT/tx.sdp" "$LABBRAT:$LB/tx.sdp"
    # Inside this held ssh session: macOS's local-network rule (TR-07).
    "${SSH[@]}" "$LABBRAT" "cd ~/$LB && ~/Applications/LunaLux/bin/lunalux-probe live tx.sdp --iface en0 \
        --duration $((SECS + 12)) --interval 1 --json --no-audio --log ~/$LB/rx.jsonl >rx.out 2>rx.err" \
        </dev/null >"$OUT/${LUNALUX_MAC_B}.ssh.log" 2>&1 &
    RXPID=$!
    sleep 3
fi

# shellcheck disable=SC2029
"${SSH[@]}" "$BRAIN" "LX14_RUN='$RUN' LX14_BIN=\"$BIN\" LX14_SIZE='$SIZE' LX14_RATE='$RATE' LX14_BUDGET='$BUDGET' \
    LX14_SECS='$SECS' LX14_DEST='$DEST' LX14_GOVERNOR='$GOVERNOR' LX14_PERF='$PERF' \
    LX14_PERF_ARGS='$PERF_ARGS' LX14_PERF_CALLERS='$PERF_CALLERS' LX14_LOCAL_RX='$LOCAL_RX' LX14_PATTERN_ARGS='$PATTERN_ARGS' LX14_ENV='$PENV' \
    bash ~/lunalux/scratch/lx14/lx14-sender-runs.sh --node ~/$REMOTE" </dev/null >"$OUT/${LUNALUX_LINUX}.ssh.log" 2>&1
say "${LUNALUX_LINUX} done $(date "+%F %T")"
[ -n "$RXPID" ] && wait "$RXPID"

scp -q -r "$BRAIN:$REMOTE/." "$OUT/${LUNALUX_LINUX}/" && "${SSH[@]}" "$BRAIN" "rm -rf ~/$REMOTE" </dev/null
if [ -n "$REMOTE_RX" ]; then
    scp -q -r "$LABBRAT:$LB/." "$OUT/${LUNALUX_MAC_B}/" && "${SSH[@]}" "$LABBRAT" "rm -rf ~/$LB; rmdir ~/lx14-scratch 2>/dev/null" </dev/null
fi

# Nothing of this run may still be running anywhere.
for h in "$BRAIN" "$LABBRAT"; do
    left=$("${SSH[@]}" "$h" "pgrep -fl 'lunalux-(pattern|probe).*lx14' || true" </dev/null)
    [ -z "$left" ] || { say "LEFTOVER on $h, killed: $left"; "${SSH[@]}" "$h" "pkill -KILL -f 'lunalux-(pattern|probe).*lx14'" </dev/null; }
done
say "end $(date "+%F %T")"
python3 "$(dirname "$SELF")/lx14-analyze.py" "$OUT"
