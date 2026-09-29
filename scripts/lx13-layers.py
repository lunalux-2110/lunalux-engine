#!/usr/bin/env python3
"""LX-13: where a Linux wall's packets die, layer by layer.

    python3 scripts/lx13-layers.py RUN_FOLDER

RUN_FOLDER is one of lx11-linux-resend.sh's (~/lunalux/scratch/lx11/<stamp>):
its layers/ holds a before and an after snapshot of every layer's counters
and a once-a-second sample of /proc/net/udp, and wall.txt the wall's
closing lines. The table reads from the wire up:

  NIC       ethtool -S: what the port took in, and what the ring missed
  kernel    softnet backlog drops, IP discards, UDP receive-buffer errors
  socket    each socket's own drop counter (/proc/net/udp's last column)
  session   what the wall's sessions counted lost by RTP sequence

The wall's own "drops" are its receive thread's (pool, queue, truncation),
never the kernel's, which is why the socket row is read here and not there.
"""
import os
import re
import sys

run = sys.argv[1]
layers = os.path.join(run, "layers")


def ethtool(tag):
    out = {}
    for line in open(f"{layers}/{tag}-ethtool.txt"):
        m = re.match(r"\s+(\S+):\s+(\d+)$", line)
        if m:
            out[m.group(1)] = int(m.group(2))
    return out


def snmp(tag):
    lines = open(f"{layers}/{tag}-snmp.txt").read().splitlines()
    out = {}
    for head, values in zip(lines[::2], lines[1::2]):
        proto = head.split(":")[0]
        for key, value in zip(head.split()[1:], values.split()[1:]):
            out[f"{proto}.{key}"] = int(value)
    return out


def softnet(tag):
    # processed, dropped (backlog full), time_squeeze (budget ran out)
    return [[int(x, 16) for x in line.split()[:3]] for line in open(f"{layers}/{tag}-softnet.txt")]


def cpu_times(tag):
    out = {}
    for line in open(f"{layers}/{tag}-stat.txt"):
        if re.match(r"cpu\d+ ", line):
            fields = line.split()
            out[fields[0]] = [int(x) for x in fields[1:8]]  # user nice system idle iowait irq softirq
    return out


def delta(after, before):
    return {k: v - before.get(k, 0) for k, v in after.items()}


def socket_drops():
    """Each socket's drop count at its first sample and at its last, by
    local address. The first sample is taken within a second of the socket
    opening, so it holds the join: the ~100 ms a session counts as
    `packets_lost_at_join`, apart from its loss."""
    drops = {}
    path = f"{layers}/udp.txt"
    if not os.path.exists(path):
        return drops
    for line in open(path):
        fields = line.split()
        if len(fields) < 13 or not fields[0].rstrip(":").isdigit():
            continue
        address, port = fields[1].split(":")
        ip = ".".join(str(int(address[i:i + 2], 16)) for i in (6, 4, 2, 0))
        key = (f"{ip}:{int(port, 16)}", fields[9])  # address, inode
        first, _ = drops.get(key, (int(fields[12]), 0))
        drops[key] = (first, int(fields[12]))
    return drops


def tiles():
    out = []
    path = os.path.join(run, "wall.txt")
    if not os.path.exists(path):
        return out
    for line in open(path):
        m = re.search(r"\[(.+?)\] .*?(\d+) packets placed, (\d+) lost in (\d+) events; "
                      r"rx (\d+) packets, (\d+) drops", line)
        if m:
            name, placed, lost, events, rx, drops = m.groups()
            out.append((name, int(placed), int(lost), int(events), int(rx), int(drops)))
    return out


nic = delta(ethtool("after"), ethtool("before"))
kernel = delta(snmp("after"), snmp("before"))
net_before, net_after = softnet("before"), softnet("after")
backlog_drops = sum(a[1] - b[1] for a, b in zip(net_after, net_before))
squeezed = sum(a[2] - b[2] for a, b in zip(net_after, net_before))
sockets = socket_drops()
walls = tiles()

at_join = sum(first for first, _ in sockets.values())
offered = sum(placed + lost for _, placed, lost, *_ in walls)
lost = sum(lost for _, _, lost, *_ in walls)


def pct(n):
    return f"{100 * n / offered:.3f} %" if offered else "--"


ring = nic.get("rx_missed_errors", 0) + nic.get("rx_no_dma_resources", 0) + nic.get("rx_fifo_errors", 0)
print("== where the tiles' packets die (all tiles together)")
print(f"  {'layer':9} {'counter':44} {'packets':>13}  of what the tiles were sent")
print(f"  {'session':9} {'sent to the tiles (placed + lost)':44} {offered:>13,}")
print(f"  {'NIC':9} {'took in (rx_pkts_nic, all traffic)':44} {nic.get('rx_pkts_nic', 0):>13,}")
print(f"  {'NIC':9} {'missed: ring full (rx_missed_errors)':44} {nic.get('rx_missed_errors', 0):>13,}  {pct(nic.get('rx_missed_errors', 0))}")
print(f"  {'NIC':9} {'no descriptor (rx_no_dma_resources)':44} {nic.get('rx_no_dma_resources', 0):>13,}  {pct(nic.get('rx_no_dma_resources', 0))}")
print(f"  {'kernel':9} {'backlog full (softnet dropped)':44} {backlog_drops:>13,}  {pct(backlog_drops)}")
print(f"  {'kernel':9} {'IP discards (Ip.InDiscards)':44} {kernel['Ip.InDiscards']:>13,}  {pct(kernel['Ip.InDiscards'])}")
run_rcvbuf = kernel["Udp.RcvbufErrors"] - at_join
print(f"  {'socket':9} {'buffer full at the join (first second)':44} {at_join:>13,}  not loss: the sessions count it apart")
print(f"  {'socket':9} {'buffer full after it (Udp.RcvbufErrors)':44} {run_rcvbuf:>13,}  {pct(run_rcvbuf)}")
print(f"  {'socket':9} {'no memory (Udp.MemErrors)':44} {kernel['Udp.MemErrors']:>13,}  {pct(kernel['Udp.MemErrors'])}")
print(f"  {'session':9} {'lost by RTP sequence':44} {lost:>13,}  {pct(lost)}")
explained = ring + backlog_drops + kernel["Ip.InDiscards"] + run_rcvbuf + kernel["Udp.MemErrors"]
if lost:
    print(f"  the counters above explain {100 * explained / lost:.0f} % of the session's loss "
          "(a multicast packet dropped at a socket is counted once per socket it missed)")
if squeezed:
    print(f"  softnet time_squeeze {squeezed:,}: the NAPI budget ran out that often (not a drop)")

print()
print("== per tile")
for name, placed, lost_n, events, rx, drops in walls:
    total = placed + lost_n
    share = f"{100 * lost_n / total:.3f} %" if total else "--"
    print(f"  {name:34} lost {lost_n:>11,} of {total:>11,} ({share}) in {events:,} events; thread drops {drops}")

print()
print("== each socket's own drop counter (/proc/net/udp): at the join, and after it")
if not sockets:
    print("  none dropped")
for (address, inode), (first, last) in sorted(sockets.items()):
    print(f"  {address:22} inode {inode:>9}  {first:>10,} at the join, {last - first:>10,} after")

print()
print("== the NIC's queues (packets this run)")
queues = sorted(((v, k) for k, v in nic.items() if re.match(r"rx_queue_\d+_packets$", k) and v > 1000),
                reverse=True)
print("  " + (", ".join(f"q{k.split('_')[2]} {v:,}" for v, k in queues) or "none above 1000"))
print(f"  Flow Director: {nic.get('fdir_match', 0):,} matched, {nic.get('fdir_miss', 0):,} missed")
print(f"  sent: {nic.get('tx_pkts_nic', 0):,} packets; tx_dropped {nic.get('tx_dropped', 0):,}, "
      f"tx_restart_queue {nic.get('tx_restart_queue', 0):,}")

print()
print("== CPU per core over the run (% of the core; cores above 10 % busy)")
print(f"  {'core':6} {'user':>5} {'sys':>5} {'irq':>5} {'soft':>5} {'idle':>5}  softnet processed")
before, after = cpu_times("before"), cpu_times("after")
for i, core in enumerate(after):
    d = [a - b for a, b in zip(after[core], before[core])]
    total = sum(d) or 1
    user, nice, system, idle, _, irq, soft = d
    if (user + nice + system + soft) * 100 / total > 10:
        processed = net_after[i][0] - net_before[i][0] if i < len(net_after) else 0
        print(f"  {core:6} {100 * (user + nice) / total:5.0f} {100 * system / total:5.0f} "
              f"{100 * irq / total:5.0f} {100 * soft / total:5.0f} {100 * idle / total:5.0f}  {processed:,}")

foreign = f"{layers}/foreign.txt"
if os.path.exists(foreign):
    busy = [line.split()[0] for line in open(foreign) if len(line.split()) == 2 and line.split()[1] != "0"]
    print()
    if busy:
        print(f"== DISTURBED: a build ran on this machine in {len(busy)} seconds of the run "
              f"({busy[0]}–{busy[-1]})")
    else:
        print("== no build ran on this machine during the run")

settings = f"{layers}/before-settings.txt"
if os.path.exists(settings):
    text = open(settings).read()
    ring_now = re.search(r"Current hardware settings:\s*RX:\s*(\d+)", text)
    keys = dict(re.findall(r"^(net\.core\.\S+) = (\S+)", text, re.M))
    print()
    print(f"== settings at the start: RX ring {ring_now.group(1) if ring_now else '?'}, "
          + ", ".join(f"{k.split('.')[-1]} {v}" for k, v in keys.items()))
