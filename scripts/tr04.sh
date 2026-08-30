#!/bin/bash
# TR-04's scripted bench day: small subcommands the human composes, not a
# wizard. Run a copy on EACH machine; every capture lands in a timestamped
# folder a session analyzes later. Nothing here starts a stream — you do
# that from the Bench page as usual; this brackets what the machine saw.
#
#   bash scripts/tr04.sh plan            # the checklist, printed
#   bash scripts/tr04.sh start <phase>   # open a bracket  (e.g. m4-to-m2)
#   bash scripts/tr04.sh stop  <phase>   # close it
#   sudo bash scripts/tr04.sh rcvq 2048  # raise the input queue (finding 2)
#   sudo bash scripts/tr04.sh mtu 9000   # jumbo on bridge0 + members
#   sudo bash scripts/tr04.sh restore    # put back EVERYTHING it changed
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1
RUN_ROOT="fixtures/validation/tr04-$(hostname -s)-$(date +%Y%m%d)"
STATE="$RUN_ROOT/saved-settings.txt"
mkdir -p "$RUN_ROOT"

snapshot() { # <folder>
    local d="$1"; mkdir -p "$d"
    { date; hostname; sw_vers; } > "$d/env.txt"
    netstat -ib > "$d/netstat-ib.txt"
    netstat -s > "$d/netstat-s.txt" 2>&1
    ifconfig -a > "$d/ifconfig.txt" 2>&1
    sysctl kern.ipc.maxsockbuf net.inet.udp.recvspace \
        net.link.generic.system.rcvq_maxlen > "$d/sysctls.txt" 2>&1
    ps -ax -o pid,pcpu,pmem,etime,comm | grep -i lunalux | grep -v grep \
        > "$d/processes.txt"
    for ep in status watch demo connections; do
        curl -s --max-time 3 "http://127.0.0.1:7810/api/$ep" \
            > "$d/api-$ep.json" 2>/dev/null
    done
    pmset -g therm > "$d/thermal.txt" 2>&1
}

save_once() { # <key> <value>  — first write wins, so restore sees originals
    grep -q "^$1=" "$STATE" 2>/dev/null || echo "$1=$2" >> "$STATE"
}

bridge_and_members() {
    echo bridge0
    ifconfig bridge0 2>/dev/null | awk '/member:/ {print $2}'
}

case "${1:-plan}" in
plan)
    cat <<'PLAN'
TR-04 bench day — run each phase on BOTH machines where it says so.
Start/stop the streams from the Bench page; this script only measures.

  1. start m4-to-m2   on both — then M4 sends (Demo), M2 watches ~60s,
     stop the demo, then: stop m4-to-m2 on both.
  2. start m2-to-m4   on both — the reverse. Same shape.
  3. sudo tr04.sh rcvq 2048   on the M2 only, then repeat phase 1 as
     phase name m4-to-m2-rcvq. (finding 2: does the ~230-packet bite grow?)
  4. sudo tr04.sh mtu 9000    on BOTH machines. Verify with:
       ping -D -s 8000 <other machine's bridge IP>
     Needs the sender's --payload-budget raised to match (brief TR-05) —
     if that flag has not shipped yet, skip this phase rather than fake it.
     Phase name m4-to-m2-jumbo.
  5. Headless receive on the M2: watch WITHOUT a viewer (probe from the
     Test panel, or close the viewer window) — phase m4-to-m2-headless.
     (finding 1/2: how much of the stall budget is the display?)
  6. sudo tr04.sh restore     on every machine you touched. Check it
     prints "nothing left changed".

Then: zip the fixtures/validation/tr04-* folder from BOTH machines and
hand them to a session together.
PLAN
    ;;
start)
    snapshot "$RUN_ROOT/${2:?phase name}-pre"
    echo "bracket open: $RUN_ROOT/$2-pre — start the streams, run the phase."
    ;;
stop)
    snapshot "$RUN_ROOT/${2:?phase name}-post"
    echo "bracket closed: $RUN_ROOT/$2-post"
    ;;
rcvq)
    [ "$(id -u)" = 0 ] || { echo "needs sudo"; exit 1; }
    save_once rcvq_maxlen "$(sysctl -n net.link.generic.system.rcvq_maxlen)"
    sysctl -w net.link.generic.system.rcvq_maxlen="${2:?value}"
    ;;
mtu)
    [ "$(id -u)" = 0 ] || { echo "needs sudo"; exit 1; }
    for ifc in $(bridge_and_members); do
        save_once "mtu_$ifc" "$(ifconfig "$ifc" 2>/dev/null | awk '/mtu/ {print $NF; exit}')"
        ifconfig "$ifc" mtu "${2:?value}" 2>&1 | sed "s/^/  $ifc: /"
    done
    ifconfig bridge0 | grep mtu
    ;;
restore)
    [ "$(id -u)" = 0 ] || { echo "needs sudo"; exit 1; }
    if [ ! -f "$STATE" ]; then echo "nothing left changed"; exit 0; fi
    while IFS='=' read -r key value; do
        case "$key" in
        rcvq_maxlen) sysctl -w net.link.generic.system.rcvq_maxlen="$value" ;;
        mtu_*) ifconfig "${key#mtu_}" mtu "$value" 2>/dev/null ;;
        esac
    done < "$STATE"
    rm -f "$STATE"
    echo "restored; nothing left changed"
    ;;
*)
    echo "usage: tr04.sh plan|start <phase>|stop <phase>|rcvq <n>|mtu <n>|restore"; exit 1 ;;
esac
