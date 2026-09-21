"""Independently check that our RTP timestamps are grandmaster time.

Joins the media group and the PTP event group at once, reads one video
RTP packet and one Sync, and compares the RTP timestamp against the
grandmaster's own originTimestamp converted to 90 kHz ticks.

A PTP-traceable sender agrees to within the gap between the two reads.
A free-running one is off by whatever its session epoch happens to be —
billions of ticks, not thousands.
"""
import socket, struct, sys, time

MEDIA_GROUP, MEDIA_PORT = "239.21.10.1", 5004
PTP_GROUP, PTP_PORT = "224.0.1.129", 319
IFACE_ADDR = "10.0.0.100"

def join(group, port):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEPORT, 1)
    s.bind(("0.0.0.0", port))          # wildcard: the only form macOS allows on 319
    mreq = socket.inet_aton(group) + socket.inet_aton(IFACE_ADDR)
    s.setsockopt(socket.IPPROTO_IP, socket.IP_ADD_MEMBERSHIP, mreq)
    s.settimeout(8)
    return s

media = join(MEDIA_GROUP, MEDIA_PORT)
ptp = join(PTP_GROUP, PTP_PORT)

# One Sync, for the grandmaster's own clock.
gm_ns = None
deadline = time.time() + 8
while time.time() < deadline:
    pkt, _ = ptp.recvfrom(2048)
    if len(pkt) >= 44 and (pkt[0] & 0x0F) == 0x00:     # Sync
        secs = int.from_bytes(pkt[34:40], "big")
        nanos = int.from_bytes(pkt[40:44], "big")
        gm_ns = secs * 10**9 + nanos
        t_gm = time.monotonic()
        break
if gm_ns is None:
    sys.exit("no PTP Sync heard")

# One video RTP packet.
pkt, _ = media.recvfrom(2048)
t_rtp = time.monotonic()
rtp_ts = struct.unpack(">I", pkt[4:8])[0]

gap_s = abs(t_rtp - t_gm)
expected = (gm_ns * 90_000 // 10**9) % (1 << 32)
delta = (rtp_ts - expected) % (1 << 32)
delta = min(delta, (1 << 32) - delta)

print(f"grandmaster time   {gm_ns/1e9:.6f} s  (ARB timescale)")
print(f"expected RTP       {expected}")
print(f"observed RTP       {rtp_ts}")
print(f"difference         {delta} ticks = {delta/90_000*1000:.2f} ms")
print(f"reads {gap_s*1000:.1f} ms apart")
slack = 90_000 // 2  # half a second of ticks
print()
if delta < slack:
    print(f"TRACEABLE: RTP timestamp is grandmaster time (within {delta} ticks)")
else:
    print(f"NOT TRACEABLE: off by {delta} ticks ({delta/90_000:.1f} s) — "
          "this is a session-epoch timeline, not the grandmaster's")
    sys.exit(1)
