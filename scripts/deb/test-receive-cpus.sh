#!/bin/bash
# The installer's own test of lunalux-receive-cpus (LX-16, LX-17), without root:
# a machine laid out like the-brain under a temporary folder, and the
# script run against it (LUNALUX_RECEIVE_CPUS_ROOT).
#
#   bash scripts/deb/test-receive-cpus.sh
#
# check-package.sh runs it on every .deb build, and the gate runs it
# through tools/lunalux-bench/tests/receive_cpus_script.rs.
#
# the-brain: 16 CPUs, CPU n and n+8 one core's two threads; ens6 at 10 Gb/s
# with 16 queue interrupts (75-90) and a link one (91), each queue's
# delivered to its own CPU before LX-16; eno1 at 1 Gb/s (60); lo. Each
# vector carries its handler's name as the kernel shows it (/proc/irq/<n>/
# ens6-TxRx-3; the link vector is plain `ens6`). Receive rings of 512, at
# most 8,192, behind a stand-in ethtool that logs every change.
set -euo pipefail
SCRIPT="$(cd "$(dirname "$0")" && pwd)/lunalux-receive-cpus"
R=$(mktemp -d)
trap 'rm -rf "$R"' EXIT
export LUNALUX_RECEIVE_CPUS_ROOT="$R"
export LUNALUX_RECEIVE_CPUS_ETHTOOL="$R/bin/ethtool"
mkdir -p "$R/bin" "$R/rings"
cat > "$R/bin/ethtool" <<'FAKE'
#!/bin/bash
# ethtool -g IF | ethtool -G IF rx N, on files: rings/IF holds the size.
R="$LUNALUX_RECEIVE_CPUS_ROOT"
case "$1" in
    -g) printf 'Ring parameters for %s:\nPre-set maximums:\nRX:\t\t8192\nRX Mini:\tn/a\nTX:\t\t8192\nCurrent hardware settings:\nRX:\t\t%s\nRX Mini:\tn/a\nTX:\t\t512\n' "$2" "$(cat "$R/rings/$2")" ;;
    -G) echo "$4" > "$R/rings/$2"; echo "$2 rx $4" >> "$R/ethtool.log"
        # A card that counts its carrier changes drops its link for a
        # second, as a real one does for a few (LX-18).
        net="$R/sys/class/net/$2"
        if [ -f "$net/carrier_changes" ]; then
            echo down > "$net/operstate"
            echo $(($(cat "$net/carrier_changes") + 1)) > "$net/carrier_changes"
            (sleep 1
             echo $(($(cat "$net/carrier_changes") + 1)) > "$net/carrier_changes"
             echo up > "$net/operstate") >/dev/null 2>&1 &
        fi ;;
esac
FAKE
chmod +x "$R/bin/ethtool"
changes() { if [ -f "$R/ethtool.log" ]; then wc -l < "$R/ethtool.log" | tr -d ' '; else echo 0; fi; }
fail() { echo "test-receive-cpus: $*" >&2; exit 1; }
# Whether a run of the script says $1 (captured first: `grep -q` in a pipe
# under pipefail would fail the script it stopped reading).
says() { local out; out=$(bash "$SCRIPT" "${@:2}"); grep -qF -- "$1" <<<"$out"; }

mkdir -p "$R/sys/devices/system/cpu" "$R/sys/class/net/lo" "$R/proc/irq" "$R/etc"
echo 0-15 > "$R/sys/devices/system/cpu/online"
for cpu in $(seq 0 15); do
    mkdir -p "$R/sys/devices/system/cpu/cpu$cpu/topology"
    core=$((cpu % 8))
    echo "$core,$((core + 8))" > "$R/sys/devices/system/cpu/cpu$cpu/topology/thread_siblings_list"
done
nic() { # name speed irq...
    local name=$1 speed=$2 irq
    shift 2
    mkdir -p "$R/sys/devices/pci/$name/msi_irqs" "$R/sys/class/net/$name"
    ln -s "$R/sys/devices/pci/$name" "$R/sys/class/net/$name/device"
    echo up > "$R/sys/class/net/$name/operstate"
    echo "$speed" > "$R/sys/class/net/$name/speed"
    echo 512 > "$R/rings/$name"
    local queue=0
    for irq in "$@"; do
        touch "$R/sys/devices/pci/$name/msi_irqs/$irq"
        mkdir -p "$R/proc/irq/$irq"
        # The last of several is the link vector, named for the interface.
        if [ $# -gt 1 ] && [ "$irq" = "${!#}" ]; then
            mkdir -p "$R/proc/irq/$irq/$name"
        else
            mkdir -p "$R/proc/irq/$irq/$name-TxRx-$queue"
            queue=$((queue + 1))
        fi
        echo 0-15 > "$R/proc/irq/$irq/smp_affinity_list"
        echo $(((irq - 76 + 16) % 16)) > "$R/proc/irq/$irq/effective_affinity_list"
    done
}
nic ens6 10000 $(seq 75 91)
nic eno1 1000 60
echo 7 > "$R/proc/irq/60/effective_affinity_list"
# What the kernel does after a write: deliver within the new list.
kernel_follows() {
    for dir in "$R"/proc/irq/*; do
        cut -d, -f1 "$dir/smp_affinity_list" | cut -d- -f1 > "$dir/effective_affinity_list"
    done
}

# 1. Before: ens6's interrupts are everywhere.
says "ens6: interrupts on CPUs 0-15, not pinned (wanted 0-1,8-9" show ||
    fail "show before setup: $(bash "$SCRIPT" show)"

# 2. setup: the conf, irqbalance told, and ens6 on two cores — CPUs 0, 1, 8
#    and 9 in turn. eno1 (1 Gb/s) and lo are left alone.
out=$(bash "$SCRIPT" setup)
[ -f "$R/etc/lunalux/receive-cpus.conf" ] || fail "setup wrote no conf"
grep -q '^reader_cpus=$' "$R/etc/lunalux/receive-cpus.conf" || fail "the conf has no reader_cpus line"
grep -q -- '--policyscript=' "$R/etc/systemd/system/irqbalance.service.d/lunalux.conf" ||
    fail "irqbalance's drop-in names no policy script"
grep -qF "ens6 receive on CPUs 0-1,8-9 (17 interrupts pinned)" <<<"$out" || fail "setup said: $out"
# LX-17: the ring, deepened, and the size it was recorded for unpin.
grep -q '^rx_ring=$' "$R/etc/lunalux/receive-cpus.conf" || fail "the conf has no rx_ring line"
grep -qF "ens6's receive ring 512 -> 2048" <<<"$out" || fail "setup said: $out"
[ "$(cat "$R/rings/ens6")" = 2048 ] || fail "ens6's ring is $(cat "$R/rings/ens6")"
[ "$(cat "$R/rings/eno1")" = 512 ] || fail "eno1's ring was changed"
[ "$(cat "$R/var/lib/lunalux/receive-rings")" = "ens6 512" ] || fail "the old ring was not recorded"
want=(0 1 8 9)
for irq in $(seq 75 91); do
    got=$(cat "$R/proc/irq/$irq/smp_affinity_list")
    [ "$got" = "${want[$(((irq - 75) % 4))]}" ] || fail "irq $irq on $got"
done
[ "$(cat "$R/proc/irq/60/smp_affinity_list")" = 0-15 ] || fail "eno1's interrupt was moved"

# 3. show, once the kernel delivers them there. LX-17: the link vector
#    (91) keeps its old CPU until it next fires; only the queues count.
kernel_follows
echo 15 > "$R/proc/irq/91/effective_affinity_list"
says "ens6: interrupts on CPUs 0-1,8-9 (pinned)" show ||
    fail "show after setup: $(bash "$SCRIPT" show)"
says "ens6: receive ring 2048" show || fail "show's ring: $(bash "$SCRIPT" show)"
# Every boot runs apply: a ring already right is not reset (each change
# drops the link), and its own size is never recorded as the old one.
before=$(changes)
bash "$SCRIPT" apply >/dev/null
[ "$(changes)" = "$before" ] || fail "apply reset a ring that was already right"
[ "$(cat "$R/var/lib/lunalux/receive-rings")" = "ens6 512" ] || fail "apply recorded its own ring as the old"

# 4. irqbalance's policy: ban ens6's, leave eno1's.
[ "$(bash "$SCRIPT" /sys/devices/pci/ens6 80)" = "ban=true" ] || fail "ens6's irq 80 not banned"
[ -z "$(bash "$SCRIPT" /sys/devices/pci/eno1 60)" ] || fail "eno1's irq 60 banned"

# 5. The operator's own choice: setup keeps their conf; apply follows it.
sed -i.bak 's/^interrupt_cpus=$/interrupt_cpus=2-3/' "$R/etc/lunalux/receive-cpus.conf"
bash "$SCRIPT" setup >/dev/null
grep -q '^interrupt_cpus=2-3$' "$R/etc/lunalux/receive-cpus.conf" || fail "setup replaced the operator's conf"
[ "$(cat "$R/proc/irq/75/smp_affinity_list")" = 2 ] || fail "irq 75 not on CPU 2"
[ "$(cat "$R/proc/irq/76/smp_affinity_list")" = 3 ] || fail "irq 76 not on CPU 3"

# 6. A faster link takes more cores, never more than half the CPUs: 25 Gb/s
#    wants six of the eight and gets four.
echo 25000 > "$R/sys/class/net/ens6/speed"
sed -i.bak 's/^interrupt_cpus=2-3$/interrupt_cpus=/' "$R/etc/lunalux/receive-cpus.conf"
says "on CPUs 0-3,8-11" apply || fail "25 Gb/s: $(bash "$SCRIPT" apply)"

# 7. LX-17: the operator's ring. Past the card's largest is the largest;
#    `keep` leaves it alone.
sed -i.bak 's/^rx_ring=$/rx_ring=16384/' "$R/etc/lunalux/receive-cpus.conf"
says "ens6's receive ring 2048 -> 8192" apply || fail "rx_ring past the max: $(bash "$SCRIPT" apply)"
sed -i.bak 's/^rx_ring=16384$/rx_ring=keep/' "$R/etc/lunalux/receive-cpus.conf"
before=$(changes)
bash "$SCRIPT" apply >/dev/null
[ "$(changes)" = "$before" ] || fail "rx_ring=keep changed the ring"
says "ens6: receive ring 8192" show || fail "show with keep: $(bash "$SCRIPT" show)"

# 8. unpin: back on every CPU, as the kernel had them, and the ring back to
#    the size it was before LunaLux.
out=$(bash "$SCRIPT" unpin)
grep -qF "17 interrupts back on every CPU (0-15)" <<<"$out" || fail "unpin: $out"
grep -qF "ens6's receive ring back to 512" <<<"$out" || fail "unpin: $out"
for irq in $(seq 75 91); do
    [ "$(cat "$R/proc/irq/$irq/smp_affinity_list")" = 0-15 ] || fail "irq $irq not back on 0-15"
done
[ "$(cat "$R/rings/ens6")" = 512 ] || fail "ens6's ring is $(cat "$R/rings/ens6") after unpin"
[ ! -e "$R/var/lib/lunalux/receive-rings" ] || fail "unpin left its record"

# 9. LX-18: a ring change drops the link, and apply returns once it is back
#    up, so whatever boots after it starts on a link that is up.
sed -i.bak 's/^rx_ring=keep$/rx_ring=/' "$R/etc/lunalux/receive-cpus.conf"
echo 4 > "$R/sys/class/net/ens6/carrier_changes"
started=$(date +%s)
out=$(bash "$SCRIPT" apply)
took=$(($(date +%s) - started))
grep -qF "ens6's receive ring 512 -> 2048" <<<"$out" || fail "apply: $out"
grep -qF "ens6's link is back." <<<"$out" || fail "apply did not wait for the link: $out"
[ "$(cat "$R/sys/class/net/ens6/operstate")" = up ] || fail "apply returned with ens6 down"
[ "$(cat "$R/sys/class/net/ens6/carrier_changes")" = 6 ] || fail "the link did not drop and return"
[ "$took" -le 5 ] || fail "apply took ${took} s for a one-second drop"
# A ring already right drops nothing and waits for nothing.
out=$(bash "$SCRIPT" apply)
! grep -qF "link is back" <<<"$out" || fail "apply waited with no ring change: $out"
# `wait` (the desktop service's) has no boot unit to wait for here.
bash "$SCRIPT" wait || fail "wait failed"
bash "$SCRIPT" unpin >/dev/null

echo "test-receive-cpus: ok"
