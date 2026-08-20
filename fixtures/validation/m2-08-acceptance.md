# M2-08 acceptance: the bench, driven from the browser

2026-08-19, on the bench (Blackmagic converter at 10.0.0.2, en5 =
10.0.0.100, MacBook Air, macOS 26.6, commit 9d6fa1d).

The M2-08 brief's real bar is that the owner can open the page and answer
"does this format run clean?" without a terminal. This is what the tool
did, driven through the same HTTP API the page uses — the browser sends
exactly these requests.

## Starting up

```
$ lunalux-bench --device 10.0.0.2 --iface en5
LunaLux Bench
  device    10.0.0.2:8090
  interface en5
  results   fixtures/validation

  open http://127.0.0.1:7810

Nothing is transmitting.
```

The panel showed all three channels idle, each with the format it had
ready and where it would send it — and one sentence of advice: *"Start a
test and it will switch a channel on for you, or press Start on a
channel."*

## A guided step, on real hardware

Asking for a **720p60** loss check while the generator was sending
1080p60:

```
phase   : needs-you
message : Set the picture generator feeding SDI 1 to 720p60.
          It is sending 1920x1080p60 at the moment.
log     : Switched SDI 1 on.
          Waiting for SDI 1: Set the picture generator feeding SDI 1 to 720p60…
```

The tool switched the channel on itself (IS-05 `master_enable` with the
paired `activate_immediate`), read the device's own stream description,
saw the wrong geometry, and stopped — polling the device until the
geometry agrees. Nothing was measured against an unverified setup. The
720p60 half of the question is a physical change to the generator that
this session could not make; the machinery in front of it is proven.

## The measurement it did run — `bench-20260819-232116`

Format loss check, "whatever is playing", 45 seconds:

```
SDI 1 is sending 1920x1080p60.
Video is arriving from SDI 1 (73,038 packets a second while sampling).

1920x1080p60 runs clean on this machine.
Every frame arrived whole, or near enough: 0.01% of packets went missing
over the whole run. This format works end to end today.

  arrived on the network card            11,677,267
  network card errors                             0
  reached this machine's networking      11,603,440
  dropped by a full receive buffer           29,222   (whole machine, not this test)
  taken in by LunaLux                    11,670,355
  dropped by the capture buffer                   0
  dropped inside LunaLux                      1,502
  placed into frames                     11,664,608
  missing from frames                         1,502
  frames arrived whole                    2,699 of 2,700
```

Loss per five-second tick: 0.116, 0.058, 0.039, 0.029, 0.023, 0.019,
0.017, 0.014, 0.013 % — a single 1,502-packet event at the join, and
nothing after it. This is M2-09's BPF result reproduced by the tool
rather than by a shell script, and it is the first 1080p60 run this
project has recorded from a browser.

## Latency snapshot — `bench-20260819-232435`

15 seconds on the same channel:

| | |
|---|---|
| Typical frame delay | 16.38 ms |
| Slowest 1 in 100 frames | 16.38 ms |
| Worst frame | 19.64 ms |

One frame period at 60 fps is 16.67 ms, so a frame is delivered about as
soon as its last packet lands.

## What each run left behind

```
bench-20260819-232116/
  manifest.json        test, format, commit, duration, sysctl state, verdict, layers
  run.jsonl            one tick every 5 s, probe live's field names
  stream-SDI-1.sdp     what the device said it was sending
  before/after .interface .ip .udp    the bracketing counters
```

`manifest.json` records the receive path as *"BPF tap (/dev/bpf*, Darwin
link-layer capture)"* — without it a 1080p60 result cannot be interpreted
at all (ADR 0012).

## Not proven here

- **720p60 clean from the browser**: needs someone at the generator.
- **Multi-stream check**: only SDI 1 had a picture on it.
- **Kernel setting sweep**: needs a person to paste `sudo` commands, by
  design — the tool prepares and verifies them but never runs them.
