# PTP-02 — the media clock is the grandmaster's, and the converter takes it

Evidence for `../../../../lunalux-meta/workflow/task-briefs/archive/PTP-02-lock-the-media-clock-and-embed-audio.md`.
Bench: prawnstar (`en5` = 10.0.0.100) sending, `BMD_Unit_A` (10.0.0.2,
NMOS on :8090) receiving, house grandmaster
`7C-2E-0D-FF-FE-1B-A4-74` on PTP domain 127.

## What is here

| file | what it is |
|---|---|
| `pattern-ptp-locked.sdp` | what `lunalux-pattern --ptp` advertises with the follower locked |
| `pattern-no-lock.sdp` | the same command pointed at an interface with no grandmaster |
| `bmd-audio-receiver-before.json` | `SDI 1/Audio`'s IS-05 `active` before PTP-02 touched it — `master_enable: false`, last fed by `UnitB.01/Audio` |
| `bmd-audio-receiver-caps.json` | the box's own declared audio capabilities, which settle the `ptime` question |
| `verify_traceable.py` | reads one RTP packet and one PTP Sync and checks our timestamps against grandmaster time |

## The two states, from the box's own wire

Locked — both essences, identically:

    a=ts-refclk:ptp=IEEE1588-2008:7C-2E-0D-FF-FE-1B-A4-74:127
    a=mediaclk:direct=0

Not locked — both essences, and the tool says so on stderr
(`ptp: NO LOCK after 6s on en0 — free-running, SDP will say localmac`):

    a=ts-refclk:localmac=64-4B-F0-14-1F-50
    a=mediaclk:direct=0

## The RTP timestamps really are grandmaster time

`verify_traceable.py`, run four times across one 42 s send:

    difference 3252 ticks = 36.13 ms
    difference 7002 ticks = 77.80 ms
    difference 6252 ticks = 69.47 ms
    difference 7002 ticks = 77.80 ms

Bounded, not drifting. **The scale is the point**, not the residual: a
sender anchored to its own session epoch sits about 2.75x10^9 ticks from
grandmaster time, and these are under 7x10^3 — a factor of 400 000.

The residual itself is the *checker's* limit, not the clock's. The
grandmaster's Sync `originTimestamp` is synthetic on an exact 125 ms grid
(M7-01), so the reference instant this script reads is quantised by up to
125 ms, and the RTP timestamp it compares against describes a frame whose
packets span ~14 ms. The clock's own accuracy is the follower's
`offset within 52.8 us`, printed at lock.

## The converter

IS-05 push of the carved essences onto **separate** receivers (the box
refuses any two-media SDP on one — NMOS-FIX-02's bisection):

    SDI 1      (video): IS-05 PATCH -> 200
    SDI 1/Audio      : IS-05 PATCH -> 200

    video: master_enable=True rtp_enabled=True group=239.21.10.3:5004 src=10.0.0.100
    audio: master_enable=True rtp_enabled=True group=239.21.10.3:5006 src=10.0.0.100

and IS-04 then reports `"subscription": {"active": true}` on
`SDI 1/Audio` — the receiver that was `master_enable: false` before.

**`ptime` is not a blocker, and the box says so itself.**
`bmd-audio-receiver-caps.json` declares two constraint sets: packet time
`0.125` and packet time `1.0` with `urn:x-nmos:cap:meta:preference: -1`.
Ours is `a=ptime:1` — supported, merely less preferred. NMOS-FIX-02
flagged the 1 vs 0.125 difference against `UnitB` and said not to chase
it; the box's own capabilities confirm that was right.

## Re-running it, including the part a machine cannot do

    bash scripts/ptp02-embed-check.sh

Starts the locked pattern, patches both receivers, prints everything
above, then holds until Ctrl-C so a person can listen to SDI 1 — and
restores both receivers on the way out. Audible 1 kHz tone is the
acceptance; silence is a real measured finding about +-50 us, not a bug
to hide.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-20-ptp-02-media-clock/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-20-ptp-02-media-clock/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-20-ptp-02-media-clock/`.*
