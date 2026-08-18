#!/bin/bash
# M2-07 bench script — run by a HUMAN in a real Terminal at the bench.
# No Claude session needed while this runs; afterwards, point a session at
# the output folder it prints.
#
#   bash scripts/bench-dispatch.sh                    # phases 1-3 (no sudo)
#   sudo bash scripts/bench-dispatch.sh --sysctl      # adds phase 4 (sysctl experiments)
#
# All runs are SHORT (45 s) — this is diagnosis, not soak testing.
# The script saves and restores every sysctl it touches (also on Ctrl-C).
set -u
IFACE="${IFACE:-en5}"
DUR="${DUR:-45}"
SDP="${SDP:-fixtures/validation/2026-08-18/sdi1.sdp}"
cd "$(dirname "$0")/.." || exit 1
OUT="fixtures/validation/bench-$(date +%Y%m%d-%H%M%S)"
mkdir -p "$OUT"
PROBE="target/release/lunalux-probe"

echo "== building probe (release) =="
export PATH="$HOME/.cargo/bin:$PATH"
cargo build --release -q -p lunalux-probe || exit 1

snap() { # snap <label>  — layered counter snapshot
  netstat -s -p udp > "$OUT/$1.udp.txt" 2>&1
  netstat -s -p ip  > "$OUT/$1.ip.txt"  2>&1
  netstat -I "$IFACE" -b > "$OUT/$1.if.txt" 2>&1
}

run() { # run <name> [sdp]  — bracketed short probe run
  local name="$1" sdp="${2:-$SDP}"
  echo "-- run: $name (${DUR}s) --"
  snap "${name}_before"
  "$PROBE" live "$sdp" --json --interval 5 --duration "$DUR" \
      > "$OUT/${name}.jsonl" 2> "$OUT/${name}.stderr.log"
  echo "exit=$?" >> "$OUT/${name}.stderr.log"
  snap "${name}_after"
  # one-line human feedback so the operator knows it worked:
  tail -1 "$OUT/${name}.jsonl" | python3 -c '
import json,sys
try:
    d=json.loads(sys.stdin.read())
    lost=d.get("packets_lost",0); placed=d.get("packets_placed",0)
    tot=lost+placed
    print(f"   placed={placed:,} lost={lost:,} ({(100*lost/tot if tot else 0):.1f}% loss)")
except Exception as e: print("   (could not summarize:", e, ")")'
}

pause() { echo; echo ">>> $1"; read -r -p "    [enter when ready] " _; }

# ---- phase 0: environment record ----
{ date; sw_vers; ifconfig "$IFACE"; sysctl net.link.generic.system 2>/dev/null; \
  sysctl kern.ipc.maxsockbuf net.inet.udp.recvspace 2>/dev/null; } > "$OUT/env.txt"
echo "environment recorded."

# ---- phase 1: model test — 720p60 should be CLEAN if the model holds ----
pause "Set the box/generator to 720p60 on SDI 1, sender enabled (IS-05 ritual). Confirm packets with: tcpdump -i $IFACE -c 20 udp"
echo "NOTE: fetch the fresh SDP if geometry changed: curl http://10.0.0.2:8090/x-nmos/connection/v1.1/single/senders/<id>/transportfile > /tmp/sdi1_720.sdp"
read -r -p "SDP path for this run [/tmp/sdi1_720.sdp]: " S; S="${S:-/tmp/sdi1_720.sdp}"
run "p1_720p60" "$S"

# ---- phase 2: threshold test — 1080p30 sits right at the predicted ceiling ----
pause "Set 1080p30 (or PsF/30 if that's what the generator offers; SKIP with ctrl-c if unavailable). Fetch fresh SDP to /tmp/sdi1_1080p30.sdp"
read -r -p "SDP path [/tmp/sdi1_1080p30.sdp]: " S; S="${S:-/tmp/sdi1_1080p30.sdp}"
run "p2_1080p30" "$S"

# ---- phase 3: baseline — 1080p60 (the known-failing case, short) ----
pause "Set 1080p60 again. Fetch fresh SDP to /tmp/sdi1_1080p60.sdp (or reuse repo sdi1.sdp if unchanged)"
read -r -p "SDP path [$SDP]: " S; S="${S:-$SDP}"
SDP1080="$S"
run "p3_1080p60_baseline" "$SDP1080"

# ---- phase 4: sysctl experiments (only with --sysctl, needs root) ----
if [[ "${1:-}" == "--sysctl" ]]; then
  if [[ $EUID -ne 0 ]]; then echo "phase 4 needs sudo — rerun: sudo bash $0 --sysctl"; exit 1; fi
  declare -a KEYS=(net.link.generic.system.rcvq_maxlen \
                   net.link.generic.system.rxpoll_interval_time \
                   net.link.generic.system.rxpoll)
  declare -A ORIG
  for k in "${KEYS[@]}"; do ORIG[$k]="$(sysctl -n "$k")"; done
  restore() { for k in "${KEYS[@]}"; do sysctl -w "$k=${ORIG[$k]}" >/dev/null 2>&1; done; \
              echo "sysctls restored."; }
  trap restore EXIT INT TERM
  printf '%s\n' "${KEYS[@]/%/=$(:)}" > /dev/null
  for k in "${KEYS[@]}"; do echo "$k=${ORIG[$k]}"; done > "$OUT/sysctl_originals.txt"

  try_sysctl() { # try_sysctl <name> <key> <value>
    echo "-- sysctl experiment: $2 = $3 --"
    if ! sysctl -w "$2=$3" > "$OUT/$1.sysctl.txt" 2>&1; then
      echo "   NOT WRITABLE — recorded, skipping run"; return
    fi
    run "$1" "$SDP1080"
    sysctl -w "$2=${ORIG[$2]}" >/dev/null 2>&1
  }
  try_sysctl "p4a_rcvq_1024" net.link.generic.system.rcvq_maxlen 1024
  try_sysctl "p4b_rcvq_4096" net.link.generic.system.rcvq_maxlen 4096
  try_sysctl "p4c_rxpoll_200us" net.link.generic.system.rxpoll_interval_time 200000
  try_sysctl "p4d_rxpoll_off" net.link.generic.system.rxpoll 0
  # combined best-guess: big queue + fast poll
  sysctl -w net.link.generic.system.rcvq_maxlen=4096 >/dev/null 2>&1 && \
  sysctl -w net.link.generic.system.rxpoll_interval_time=200000 >/dev/null 2>&1 && \
  run "p4e_combined" "$SDP1080"
  restore; trap - EXIT INT TERM
fi

echo
echo "================================================================"
echo "DONE. Everything is in: $OUT"
echo "Leave the bench; start/resume a Claude session and say:"
echo "  \"Analyze $OUT per M2-07\""
echo "================================================================"
