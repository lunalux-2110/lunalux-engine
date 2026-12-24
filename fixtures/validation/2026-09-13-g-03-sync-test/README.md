# G-03 acceptance — the A/V sync test pattern (2026-09-13)

Implementation session, dev M2 (`prawnstar`), loopback. `lunalux-pattern
sync-test`: three beeps at 1 kHz with a white circle on each, then a
fourth at 2 kHz with a larger yellow one, and a ball that lands on every
blip. Both essences off one media clock.

## The acceptance, in three parts

**1. The source is exact.** `the_accent_beep_and_the_accent_circle_are_the_same_instant`
(in `tools/lunalux-pattern/src/sync_test.rs`) consults no schedule: it
finds the accent beep by *measuring the pitch of the emitted samples*,
finds the accent circle by looking for a colour no other circle uses in
the *emitted pgroups*, and compares the two media-clock instants. It runs
at 24, 25, 30, 50 and 60 fps and requires agreement within one frame. At
every rate that divides 48 kHz the frame→sample conversion has no
remainder at all, which `every_onset_is_the_same_instant_in_both_units`
asserts separately.

**2. It survives the wire.** `received-accent-frame.png` is frame 301 of
the stream as **received** by `probe live` over loopback at 640x360p60 —
not a render, a decoded PNG of what came back. The accent circle is
yellow and larger, the other three are dim, and the ball is resting on
it. Accent frames arrived at receiver indices 60, 301 and 540: **241 and
239 frames apart, against the 240 the four-blip bar is**, which is the
bar period surviving the network to within the one frame the receiver's
own sampling can resolve.

**3. It is audible and visible together.** `viewer-sync-point.png` is
`viewer-dev` at 1280x720p60 with M5-01b's audio out: the beeps came out
of the speakers and the ball is caught mid-landing on a lit circle. The
overlay reads **A/V skew +0.958 ms (in tolerance ±1.0 ms, +1.000 ms of it
declared packetization)** — so the measured skew and the visible one
agree, which is the whole reason both halves exist.

| | |
|---|---:|
| viewer run | 28 s, 1280x720p60 + blips |
| frames ok / damaged / packets lost | 1,683 / **0** / **0** |
| audio packets / lost / payload errors | 9,018 / **0** / **0** |
| sender frame slots **skipped** | **0** |
| A/V skew (viewer) | +0.958 ms |
| A/V skew (probe, 640x360 run) | +0.982 ms |

## Why `slots skipped: 0` is the line that matters

Both essences are functions of the sender's epoch, so they cannot drift
apart — *unless* the producer falls behind the frame grid, because then
the frame the generator calls `tick` is sent in slot `tick + skipped` and
the picture has moved forward without the sound. Both runs report **0
skipped**, which is what makes the alignment claim above true of these
runs and not only of the arithmetic.

`sync-test` says so itself when it is not true: a run that skips a slot
prints a warning naming the count and stating that the run is not a valid
sync reference. A test signal that quietly misreported its own alignment
would be worse than no test signal.

## Reading it yourself

```
lunalux-pattern sync-test --size 1280x720 --rate 60 --dest 239.20.20.1:6000 \
    --bounce --sdp-out /tmp/sync.sdp
viewer-dev --sdp /tmp/sync.sdp
```

Then **press `h`** to hide the viewer's stats overlay: at 1280x720 it
covers the left third of the picture, and the first of the four circles
is behind it. (The overlay says `h hides this` at its foot; this is the
first pattern where it matters, because this one's content is spread
across the full width rather than filling it.)

What to look for: the ball lands on a circle at the same instant the beep
starts, and the fourth landing is the big yellow one with the higher
pitch. If the sound arrives after the landing, that delay is the skew —
and the overlay's own number should agree with what you just saw.

## Caveats, stated

- **Loopback only**, and both runs sent to a unicast address with nothing
  listening on the RTCP port and no receiver for the first two seconds.
  That is what the sender's `drops` and its `[unexplained drops]` flag
  are: ICMP port-unreachable on a connected socket, a pre-existing
  property of sending unicast to a port nobody holds, and not loss. The
  *receiver's* counters are the ones that matter here and they are zero
  on both essences.
- **The eye, not an instrument.** Part 3 is a human judgement; parts 1
  and 2 are the measurements behind it. A person watching this cannot
  resolve a millisecond — that is what `probe live`'s figure is for. What
  a person *can* do is catch a skew of tens of milliseconds instantly,
  and catch the kinds of wrongness no single number describes.
- **No third-party receiver has seen this.** The signal is standard
  enough that it should read on anything, but nothing outside this
  project has looked at it.
- Frame rates are whole numbers (`lunalux-pattern` sends no fractional
  rates yet), so 59.94 is untested — and it is the one family where the
  frame→sample conversion would not be exact.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-13-g-03-sync-test/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-13-g-03-sync-test/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-13-g-03-sync-test/`.*
