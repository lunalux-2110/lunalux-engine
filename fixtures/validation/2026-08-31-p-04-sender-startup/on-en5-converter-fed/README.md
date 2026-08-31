# P-04 on the real wire — checklist item 26a

2026-08-31, run by a session with the owner's bench up. This is the run
P-04's loopback work could not do: `lo0` has no NIC and no driver queue,
so the one surviving hypothesis — that a starting sender competes with
arriving streams for the same hardware — was unaskable there.

## First attempt: invalid, and worth recording so nobody repeats it

`IFACE=en5 bash scripts/p04-sender-startup.sh start 3 viewer` — the
command P-04's notes recommended — reported **44% packet loss and 1712
damaged frames of 1805 on all three streams**. That is not the defect.

The harness *generates* the arriving streams as well as receiving them,
which is free on loopback and impossible on a 10 GbE link:

| | packets/s | bandwidth |
|---|---|---|
| 4 senders (3 arriving + 1 new) | 1,039,752 | **10.6 Gb/s** |
| 3 streams received | 779,814 | 8.0 Gb/s |

**10.6 Gb/s of transmit on a 10 Gb link.** The run was oversubscribed
before it began, and 44% loss is the link saying so. `rx … 0 drops` on
every stream confirms nothing was lost in our receive path — the packets
never arrived.

**The harness's `IFACE=` option is only honest for small stream counts.**
Its own header says to point it at a real interface "with the converter
feeding the streams", and that is the part that cannot be expressed in
the argument list. Fixed here by not using it.

## The real configuration, and the answer

Converter feeding three 1080p60 streams (`239.10.10.1-3`) into `en5`;
`viewer-dev` on all three; our own `lunalux-pattern` started at t=15 s of
a 30 s run, sending to a group nothing was listening to. TX ≈ 2.7 Gb/s,
RX ≈ 8.0 Gb/s — comfortably inside the link.

| arm | damaged frames | packets lost | loss |
|---|---|---|---|
| baseline — nothing starts | **5** | 2,814 in 127 events | 0.036% |
| start — our sender at t=15 s | **9** | 2,140 in 85 events | 0.028% |

**Starting a sender did not disturb the arriving streams.** The arm with
the transition lost *fewer* packets in *fewer* events than the arm
without it. Four damaged frames separate them across 5,377 frames, in
opposite directions on the two measures — that is noise, not a signal.

And both arms sit on **this project's long-standing three-stream
residual** (~0.027%, in STATUS's open questions since M4), which is
present with or without anything of ours transmitting.

## What this means for P-04

The fifth hypothesis is not confirmed. Every hypothesis P-04 raised has
now been excluded by measurement, on the hardware the effect was reported
on. The brief's acceptance — "starting a sender produces no damaged
frames" — is met by the current code, so **there is nothing to fix and
nothing was changed.**

That leaves the owner's original bench observation unexplained rather than
contradicted. Two differences between that day and this run are worth
holding on to if it recurs: the streams were being *watched in Bench*
rather than by a bare viewer, and the sender was started *from the page*
(which spawns a process, writes an SDP and patches a receiver) rather
than from a command line. If it happens again, that is where to look —
not in the sender's own startup, which is now measured twice and cheap
both times.
