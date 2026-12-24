# M5-01b acceptance — A/V sync measured, and audio out of the viewer (2026-09-13)

Implementation session, dev M2 (`prawnstar`), loopback. Phase 2 of the
M5-01 brief: RTCP Sender Report consumption, A/V pairing, measured skew as
a stat, and `viewer-dev` audio out.

## The acceptance, in one line

**45 s of 1080p60 video and a 2110-30 L24 tone from one sender: 2,701
video frames and 45,015 audio packets, 0 lost on either essence, 45
Sender Reports read for each essence with 0 unreadable, and A/V skew
measured at +1.182 ms — of which 1.000 ms is the packetization the
sender's own description declares, leaving 0.182 ms unaccounted.**

`acceptance-45s.txt` is the run, in `--release`, which the report line
states so a debug number can never be mistaken for it.

| | |
|---|---:|
| duration | 45.0 s |
| video frames / damaged / lost | 2,701 / **0** / **0** |
| audio packets / lost (net) / payload errors | 45,015 / **0** / **0** |
| Sender Reports read (video / audio) | 45 / 45 |
| RTCP parse errors, RX drops | **0**, **0** |
| sender packets queued / dropped / late | 11,713,335 / **0** / **0** |
| **A/V skew, mean** | **+1.182 ms** |
| declared by the description | +1.000 ms |
| **unaccounted** | **+0.182 ms** |
| skew range over the run | +0.634 .. +2.296 ms |
| skew samples | 45,134 |

The run is 45 seconds *including* its 2.5 s warm-up, not on top of it:
the project's cap is on the run.

## Why the expected answer is not zero

An ST 2110-30 packet's RTP timestamp is the instant of its **first**
sample, and no sender can emit a millisecond of audio before that
millisecond exists. So an audio packet leaves at least one packet time
after the instant it claims, and a conformant sender leaves at exactly
one. ST 2110-21's `TROFF` is the video essence's half of the same story:
how long after a frame's own instant that frame's first packet goes out.

Both numbers are in the description — `a=ptime:1` and no `TROFF` here —
so the engine computes what the sender has *declared* its packetization
contributes and judges the measurement against that. That is
frame-model.md's ratified rule applied to a new number: a consumer asking
"is this stream in sync?" must not have to subtract the sender's declared
behaviour first. Only the provable floor is accounted for — a sender that
buffers *more* than it declared reads as skew, correctly — and the raw
measurement is never hidden.

So the claim this run supports is: **the sender's two essences are within
0.182 ms of what its own description says they should be.**

## What the measurement is

For each essence, its Sender Report ties its RTP timeline to a clock
reading, so every packet has a *delay*: how long after the instant it
claims to be from it reached us. The skew is the difference of the two
delays, and **both clock epochs cancel in that subtraction** — the
arrival stamps carry the receiver's process-start epoch, the sender
instants carry either 1900 or something arbitrary, and neither survives.
That is what makes it work with no PTP at either end and no shared clock
on the wire, which is ADR 0014's consequence note made into code.

Positive means audio is late relative to video.

## `tap-density.txt` — the measurement's own floor on the BPF path

Three otherwise-identical runs at three video geometries:

| geometry | video pkt/s | measured skew | unaccounted |
| --- | ---: | ---: | ---: |
| 320x180p60 | 7,200 | +0.963 ms | −0.037 ms |
| 960x540p60 | 64,380 | +1.382 ms | +0.382 ms |
| 1920x1080p60 | 257,520 | +1.556 ms | +0.556 ms |

The stream is the same in all three. What changes is the *measurement*:
on the Darwin BPF path an `rx_time` is the timebase read once per
`read()` batch, backdated within the batch (M3-04, packet-model.md), so a
dense tap's stamps land close to the truth and a sparse one's land up to
the poll cadence late. Pairing a 1 ms audio flow with a video flow 36x
denser puts the difference between the two taps' stamping straight into
the skew.

The 45 s acceptance measures +1.182 ms at 1920x1080 rather than the
+1.556 ms here because it runs inside a test binary whose sessions name
no interface and therefore take the socket receive path, where the kernel
stamps every packet individually and the effect does not exist.

**This is a property of the receive path, not of the stream**, and it is
the honest floor on what a BPF-tapped A/V measurement can resolve on this
platform. It is worth knowing before anyone reads a sub-millisecond skew
figure off a bench run.

## `probe-live-1080p60.txt` — the operator-facing form

30 s of the release `probe live` binary against the release
`lunalux-pattern` sender, both essences, on `lo0`. Exit code 0 (nothing
unexplained on either essence). Audio gets its own stats line, and the
skew is on it:

```
audio: packets 30018 delivered / 0 lost (0 net, 0 at_join, 0 events) / ...
       rtcp 62 reports (0 unreadable) |
       A/V skew +1.592 ms (in tolerance ±1.0 ms, +1.000 ms of it declared
       packetization, 31303 samples, via RTCP sender reports)
```

`--json` carries the same as a second object per tick with
`"kind":"audio"`, including an `avsync` member with `basis`, `refusal`,
`skew_ns`, `mean_ns`, `min_ns`, `max_ns`, `expected_ns`, `departure_ns`
and `within_tolerance`.

## `viewer-av-sync.png` — the tone beside the picture

28 s of `viewer-dev` on the same stream: colour bars on screen, the 1 kHz
L24 tone out of the machine's speakers, and the readout under the session
counters. The snapshot is what the window was showing at 22 s:

```
A/V skew +1.198 ms (in tolerance ±1.0 ms, +1.000 ms of it declared
                    packetization, 23195 samples, via RTCP sender reports)
audio out: MacBook Air Speakers (2ch 48000 Hz), 22 ms buffered
```

1,319 frames, 0 damaged, 0 packets lost, **no audio gaps, no underruns,
no overruns**. The skew line is green because the measurement is inside
tolerance; it turns orange when it is not, and stays uncoloured while
there is no measurement — "we have not looked" and "we looked and it is
fine" must not read the same.

The buffer depth is on its own line because it is a different fact: the
skew is a property of the sender and the network, and the 22 ms is this
viewer's own contribution, which no measurement of the stream can see.
Against the video path's measured 16.4 ms p50 arrival-to-delivery, the
two are in the same range rather than one being tens of milliseconds
behind the other.

## What is NOT established

- **Loopback only.** No NIC, no switch, no third-party device has seen
  any of this. Nothing has read a Sender Report from a piece of equipment
  that is not us, which is the single most valuable thing still missing:
  every shape in `crates/lunalux-stream/tests/vectors/rtcp/` that our own
  sender cannot produce is checked against the RFC, not against a device.
- **The `mediaclk` fallback is proven against our own sender only.** It
  agrees with the Sender Report basis to well inside tolerance
  (`the_mediaclk_fallback_measures_the_same_stream_the_same_way`), which
  is the only claim it makes, but no third-party SDP has exercised it.
- **No wallclock-disciplined sender has been measured.** `SystemTimeBase`
  now has a wallclock (ADR 0014) and the sender uses it, so the NTP
  fields in these runs are real dates — but the step exposure ADR 0014
  accepted (an NTP correction landing between the two essences' reports)
  has not been observed, only reasoned about and left visible in the
  min/max.
- **No drift correction in the viewer's audio.** The sender's 48 kHz and
  the sound device's 48 kHz are different clocks; nothing resamples. At
  ±50 ppm a 22 ms buffer takes minutes to cross, and the correction when
  it does is a counted gap. A 28 s run cannot show this either way.
- **Stereo, 1 ms, 48 kHz.** Same envelope as M5-01a.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-13-m5-01b-av-sync/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-13-m5-01b-av-sync/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-13-m5-01b-av-sync/`.*
