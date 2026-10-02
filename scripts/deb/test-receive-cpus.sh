#!/bin/bash
# The installer's own test of lunalux-receive-cpus (LX-16), without root:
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
# delivered to its own CPU before LX-16; eno1 at 1 Gb/s (60); lo.
set -euo pipefail
SCRIPT="$(cd "$(dirname "$0")" && pwd)/lunalux-receive-cpus"
R=$(mktemp -d)
trap 'rm -rf "$R"' EXIT
export LUNALUX_RECEIVE_CPUS_ROOT="$R"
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
    for irq in "$@"; do
        touch "$R/sys/devices/pci/$name/msi_irqs/$irq"
        mkdir -p "$R/proc/irq/$irq"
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
want=(0 1 8 9)
for irq in $(seq 75 91); do
    got=$(cat "$R/proc/irq/$irq/smp_affinity_list")
    [ "$got" = "${want[$(((irq - 75) % 4))]}" ] || fail "irq $irq on $got"
done
[ "$(cat "$R/proc/irq/60/smp_affinity_list")" = 0-15 ] || fail "eno1's interrupt was moved"

# 3. show, once the kernel delivers them there.
kernel_follows
says "ens6: interrupts on CPUs 0-1,8-9 (pinned)" show ||
    fail "show after setup: $(bash "$SCRIPT" show)"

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

# 7. unpin: back on every CPU, as the kernel had them.
says "17 interrupts back on every CPU (0-15)" unpin || fail "unpin: $(bash "$SCRIPT" unpin)"
for irq in $(seq 75 91); do
    [ "$(cat "$R/proc/irq/$irq/smp_affinity_list")" = 0-15 ] || fail "irq $irq not back on 0-15"
done

echo "test-receive-cpus: ok"
